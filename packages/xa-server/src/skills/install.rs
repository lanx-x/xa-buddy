use super::*;
use crate::api::updates::newer;

const RECEIPT: &str = ".xa-install.json";

pub(super) fn clear_receipt(dir: &Path) -> Result<()> {
    match std::fs::remove_file(dir.join(RECEIPT)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}
pub(super) fn is_registry(dir: &Path, m: &SkillManifest) -> bool {
    std::fs::read(dir.join(RECEIPT))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|v| {
            v["source"] == crate::store::OFFICIAL_REGISTRY_ID
                && v["id"] == m.id
                && v["version"] == m.version
        })
}

pub(super) fn recover(root: &Path) -> Result<()> {
    let pending = root.join(".rollback");
    std::fs::create_dir_all(&pending)?;
    for entry in std::fs::read_dir(pending)? {
        let backup = entry?.path();
        let id = backup.file_name().unwrap().to_string_lossy();
        if !is_valid_skill_id(&id) || !backup.join("skill.toml").is_file() {
            continue;
        }
        let target = root.join(id.as_ref());
        if target.exists() {
            std::fs::remove_dir_all(&target)?
        }
        std::fs::rename(&backup, &target)?;
        warn!(skill_id=%id,"已恢复中断更新前的技能");
    }
    Ok(())
}

impl SkillManager {
    pub async fn install_catalog(
        self: &Arc<Self>,
        item: &RemoteCatalogSkill,
        update: bool,
    ) -> Result<Vec<SkillSummary>> {
        if let Some(msg) = &item.blocked_reason {
            bail!("{msg}")
        }
        let url = item
            .download_url
            .as_deref()
            .context("当前平台没有可用安装包")?;
        let expected = item.sha256.as_deref().context("缺少 SHA-256")?;
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .with_context(|| format!("failed to download skill archive from {url}"))?;
        if !resp.status().is_success() {
            bail!("download failed with HTTP {}", resp.status());
        }
        if let Some(len) = resp.content_length() {
            if len > 64 * 1024 * 1024 {
                bail!("skill archive exceeds 64 MiB limit");
            }
        }
        let bytes = resp
            .bytes()
            .await
            .context("failed to read downloaded skill archive")?;
        if bytes.len() > 64 * 1024 * 1024 {
            bail!("skill archive exceeds 64 MiB limit");
        }

        verify_sha256_hex(&bytes, expected)?;
        self.apply_package(&bytes, Some(item), update).await
    }

    pub(super) async fn apply_package(
        self: &Arc<Self>,
        zip_bytes: &[u8],
        item: Option<&RemoteCatalogSkill>,
        update: bool,
    ) -> Result<Vec<SkillSummary>> {
        let _guard = self.lifecycle_lock.lock().await;
        let staging = self
            .custom_skills_dir
            .join(".staging")
            .join(Uuid::new_v4().to_string());
        let tmp_dir = staging.join("package");
        std::fs::create_dir_all(&tmp_dir)?;
        let result = self
            .switch_package(zip_bytes, item, update, &staging, tmp_dir)
            .await;
        let _ = std::fs::remove_dir_all(staging);
        result
    }

    async fn switch_package(
        self: &Arc<Self>,
        zip_bytes: &[u8],
        item: Option<&RemoteCatalogSkill>,
        update: bool,
        staging: &Path,
        tmp_dir: PathBuf,
    ) -> Result<Vec<SkillSummary>> {
        let pkg_root = extract(zip_bytes, tmp_dir)?;
        let (manifest, _, _) = load_manifest(&pkg_root.join("skill.toml"))?;
        check_runtime(&manifest)?;
        let skill_id = manifest.id.clone();
        let ep = Path::new(&manifest.entrypoint);
        if ep.components().any(|p| {
            !matches!(
                p,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            bail!("非法入口路径")
        }
        let ep = pkg_root.join(ep);
        validate_binary_for_host(&read_file_head(&ep, 64)?, &self.deploy_info())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o755))?;
        }
        clear_receipt(&pkg_root)?;
        let id = &skill_id;
        let target = self.custom_skills_dir.join(id);
        let backup = self.custom_skills_dir.join(".rollback").join(id);
        let exists = target.try_exists()?;
        if backup.exists() || target.is_symlink() {
            bail!("请先检查技能目录或待恢复的备份")
        }
        if let Some(entry) = item {
            if entry.id != *id
                || entry.version != manifest.version
                || entry.source_id != crate::store::OFFICIAL_REGISTRY_ID
            {
                bail!("安装包与集市记录不符")
            }
            std::fs::write(
                pkg_root.join(RECEIPT),
                serde_json::to_vec(
                    &serde_json::json!({"id":id,"source":entry.source_id,"version":entry.version,"sha256":entry.sha256}),
                )?,
            )?;
        }
        let data = std::path::absolute(self.store.skill_data_dir(id))?;
        let config = std::path::absolute(self.store.skill_config_path(id))?;
        std::fs::create_dir_all(&data)?;
        let stamp = data.join(".setup_stamp");
        let previous_stamp = std::fs::read(&stamp).ok();
        let mut enabled = true;
        let mut previous_pending = None;
        let running = {
            let mut map = self.skills.write().await;
            if let Some(old) = map.get_mut(id) {
                if old.dir != target || !exists || old.setup_cancel.is_some() {
                    bail!("技能目录不匹配或正在安装")
                }
                if item.is_some() {
                    if !update
                        || old.source != "registry"
                        || !is_registry(&target, &old.manifest)
                        || !newer(&old.manifest.version, &manifest.version)
                    {
                        bail!("只能更新从技能集市安装的较低版本")
                    }
                    let mut added: Vec<_> = manifest
                        .permissions
                        .iter()
                        .filter(|name| !old.manifest.permissions.contains(name))
                        .cloned()
                        .collect();
                    added.sort();
                    added.dedup();
                    let missing = {
                        let grants = self.grants.read().unwrap();
                        added
                            .iter()
                            .any(|name| !grants.get(id).is_some_and(|g| g.contains(name)))
                    };
                    if missing {
                        old.pending_permissions = Some(PendingPermissions {
                            installed_version: old.manifest.version.clone(),
                            version: manifest.version.clone(),
                            permissions: added,
                        });
                        drop(map);
                        self.persist_state().await?;
                        bail!("新版需要新增权限，请在技能中心授权后重试更新")
                    }
                }
                enabled = old.enabled;
                previous_pending = old.pending_permissions.clone();
                old.running.take()
            } else {
                if update || exists {
                    bail!("安装状态已变化，请刷新后重试")
                }
                None
            }
        };
        if let Some(child) = running {
            stop_child_gracefully(id, child).await;
        }
        let removed = self.uninstalled.write().await.remove(id);
        let mut swapped = false;
        let res: Result<Vec<SkillSummary>> = async {
            if exists {
                std::fs::rename(&target, &backup)?;
            }
            std::fs::rename(&pkg_root, &target)?;
            swapped = true;
            if stamp.exists() {
                std::fs::remove_file(&stamp)?;
            }
            if enabled {
                if let Some(cmd) = manifest
                    .setup
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let mut child = setup_command(&target, id, &data, &config, cmd).spawn()?;
                    if let Some(out) = child.stdout.take() {
                        spawn_log_pipe(id.clone(), "stdout", out);
                    }
                    if let Some(out) = child.stderr.take() {
                        spawn_log_pipe(id.clone(), "stderr", out);
                    }
                    let status = tokio::time::timeout(SETUP_TIMEOUT, child.wait())
                        .await
                        .context("安装依赖超时")??;
                    if !status.success() {
                        bail!("安装依赖失败 {status}")
                    }
                    std::fs::write(&stamp, compute_setup_stamp(&manifest.version, cmd))?;
                }
            }
            let list = self.scan_and_start_locked(false, Some(id)).await?;
            let current = list
                .iter()
                .find(|s| s.id == *id && s.version == manifest.version)
                .context("技能未加载")?;
            if current.enabled && current.status != SkillRunStatus::Running {
                bail!(
                    "{}",
                    current.error.as_deref().unwrap_or("技能未通过健康检查")
                )
            }
            self.persist_state().await?;
            if exists {
                std::fs::rename(&backup, staging.join("previous"))?;
            }
            Ok(list)
        }
        .await;
        if let Err(err) = res {
            if removed {
                self.uninstalled.write().await.insert(id.clone());
            }
            let running = self
                .skills
                .write()
                .await
                .get_mut(id)
                .and_then(|s| s.running.take());
            if let Some(child) = running {
                stop_child_gracefully(id, child).await;
            }
            if swapped {
                std::fs::remove_dir_all(&target)?;
            }
            if backup.exists() {
                std::fs::rename(&backup, &target)?;
            }
            if let Some(bytes) = previous_stamp {
                std::fs::write(&stamp, bytes)?;
            } else {
                let _ = std::fs::remove_file(&stamp);
            }
            if exists {
                let list = self.scan_and_start_locked(false, Some(id)).await?;
                if let Some(old) = self.skills.write().await.get_mut(id) {
                    old.pending_permissions = previous_pending;
                }
                self.persist_state().await?;
                if enabled
                    && !list
                        .iter()
                        .any(|s| s.id == *id && s.status == SkillRunStatus::Running)
                {
                    bail!("{err:#}，原文件已恢复，请检查技能启动日志")
                }
                bail!("{err:#}，已恢复原版本")
            }
            self.skills.write().await.remove(id);
            return Err(err);
        }
        res
    }
}
fn extract(zip_bytes: &[u8], tmp_dir: PathBuf) -> Result<PathBuf> {
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(cursor).context("invalid zip archive")?;
    if archive.len() > 2048 {
        bail!("zip archive contains too many entries");
    }

    let mut total_bytes: u64 = 0;
    const MAX_UNZIPPED_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let Some(enclosed) = file.enclosed_name().map(|p| p.to_path_buf()) else {
            bail!("zip archive contains unsafe path");
        };
        let dest = tmp_dir.join(&enclosed);
        if file.is_dir() {
            std::fs::create_dir_all(&dest)?;
        } else {
            total_bytes = total_bytes.saturating_add(file.size());
            if total_bytes > MAX_UNZIPPED_BYTES {
                bail!("zip archive exceeds maximum allowed size");
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&dest)?;
            std::io::copy(&mut file, &mut out)?;
        }
    }

    // Locate skill.toml at root or one level deep
    let pkg_root = if tmp_dir.join("skill.toml").is_file() {
        tmp_dir.clone()
    } else {
        let mut found = None;
        for entry in std::fs::read_dir(&tmp_dir)? {
            let p = entry?.path();
            if p.is_dir() && p.join("skill.toml").is_file() {
                found = Some(p);
                break;
            }
        }
        found.ok_or_else(|| anyhow::anyhow!("skill.toml not found in zip package"))?
    };

    Ok(pkg_root)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    const GOOD: &str = r#"#!/usr/bin/env python3
from http.server import HTTPServer, SimpleHTTPRequestHandler
import os
host, port = os.environ["XA_SKILL_LISTEN_ADDR"].split(":")
HTTPServer((host,int(port)), SimpleHTTPRequestHandler).serve_forever()
"#;
    fn package(prefix: &str, version: &str, extra: &str, entry: &str) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let manifest =
            format!("id='test'\nname='Test'\nentrypoint='run'\nversion='{version}'\n{extra}");
        for (file, contents) in [
            ("skill.toml", manifest.as_str()),
            ("run", entry),
            ("health", "{}"),
            (
                RECEIPT,
                r#"{"source":"official","id":"test","version":"1.0.0"}"#,
            ),
        ] {
            zip.start_file(
                format!("{prefix}{file}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }
    fn item(version: &str) -> RemoteCatalogSkill {
        serde_json::from_value(serde_json::json!({
            "id":"test","name":"Test","version":version,"description":"","compatible":true,"supported_platforms":[],
            "keywords":[],"source_id":"official","source_name":"Test","installed":false,"has_update":false
        })).unwrap()
    }
    #[tokio::test]
    async fn web_permissions_persist_and_gate_updates() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xa-permissions-{}", Uuid::new_v4()));
        let store = PersistentStore::new(root.clone())?;
        let mut state = SkillsStateRecord::default();
        state.enabled.insert("test".into(), false);
        store.save_skills_state(&state)?;
        let manager = || {
            SkillManager::new(
                root.join("builtin"),
                root.join("custom"),
                String::new(),
                store.clone(),
                broadcast::channel(10).0,
            )
        };
        let mgr = manager()?;
        let v1 = package("", "1.0.0", "permissions=['proactive']", GOOD);
        let list = mgr.apply_package(&v1, Some(&item("1.0.0")), false).await?;
        assert!(!list[0].enabled);
        assert_eq!(list[0].permissions, ["proactive"]);
        assert!(list[0].granted_permissions.is_empty());
        assert!(mgr
            .update_permissions("test", "1.0.0", None, HashSet::from(["send_udp".into()]))
            .await
            .is_err());
        assert!(mgr
            .update_permissions("test", "invalid", None, HashSet::from(["proactive".into()]))
            .await
            .is_err());
        mgr.update_permissions("test", "1.0.0", None, HashSet::from(["proactive".into()]))
            .await?;
        drop(mgr);
        let mgr = manager()?;
        assert_eq!(
            mgr.scan_and_start().await?[0].granted_permissions,
            ["proactive"]
        );
        let v2 = package("", "2.0.0", "permissions=['proactive','send_udp']", GOOD);
        assert!(mgr
            .apply_package(&v2, Some(&item("2.0.0")), true)
            .await
            .is_err());
        let old = mgr.list_skills().await.remove(0);
        assert_eq!(old.version, "1.0.0");
        assert_eq!(old.pending_permissions.unwrap().permissions, ["send_udp"]);
        drop(mgr);
        let mgr = manager()?;
        assert_eq!(
            mgr.scan_and_start().await?[0]
                .pending_permissions
                .as_ref()
                .unwrap()
                .version,
            "2.0.0"
        );
        assert!(mgr
            .update_permissions(
                "test",
                "1.0.0",
                Some("invalid"),
                HashSet::from(["proactive".into(), "send_udp".into()])
            )
            .await
            .is_err());
        mgr.update_permissions(
            "test",
            "1.0.0",
            Some("2.0.0"),
            HashSet::from(["proactive".into(), "send_udp".into()]),
        )
        .await?;
        let list = mgr.apply_package(&v2, Some(&item("2.0.0")), true).await?;
        assert_eq!(list[0].granted_permissions, ["proactive", "send_udp"]);
        assert!(list[0].pending_permissions.is_none());
        let access = SkillAccess {
            generation: 1,
            id: "test".into(),
            addr: String::new(),
            secret: String::new(),
            dir: root.join("custom/test"),
            media_id: String::new(),
            permissions: HashSet::from(["proactive".into(), "send_udp".into()]),
            grants: mgr.grants.clone(),
            builtin: false,
        };
        assert!(access.allows("send_udp"));
        mgr.update_permissions("test", "2.0.0", None, HashSet::new())
            .await?;
        assert!(mgr.list_skills().await[0].granted_permissions.is_empty());
        assert!(!access.allows("send_udp"));
        assert!(store.load_skills_state()?.grants["test"].is_empty());
        mgr.uninstall_skill("test", false).await?;
        assert!(!store.load_skills_state()?.grants.contains_key("test"));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn package_replacement_and_rollback() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xa-test-{}", Uuid::new_v4()));
        let store = PersistentStore::new(root.clone())?;
        let mgr = SkillManager::new(
            root.join("builtin"),
            root.join("custom"),
            String::new(),
            store.clone(),
            broadcast::channel(10).0,
        )?;
        let v1 = package("", "1.0.0", "", GOOD);
        mgr.apply_package(&v1, Some(&item("1.0.0")), false).await?;
        mgr.update_triggers(
            "test",
            SkillTriggers {
                keywords: vec!["自定义触发词".into()],
                ..Default::default()
            },
        )
        .await?;
        store.save_skill_config("test", &serde_json::json!({"value":42}))?;
        for (extra, entry, reason) in [
            ("setup='exit 1'", GOOD, "已恢复原版本"),
            ("", "#!/bin/sh\nexit 2\n", "已恢复原版本"),
            ("permissions=['send_udp']", GOOD, "新增权限"),
            ("min_server_version='999.0.0'", GOOD, "需要服务端"),
        ] {
            let bad = package("nested/", "2.0.0", extra, entry);
            let err = mgr
                .apply_package(&bad, Some(&item("2.0.0")), true)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err:#}");
            let old = mgr.list_skills().await;
            assert_eq!(old[0].version, "1.0.0");
            assert_eq!(old[0].status, SkillRunStatus::Running);
        }
        let v2 = package("", "2.0.0", "setup='true'", GOOD);
        assert!(mgr
            .apply_package(&v2, Some(&item("3.0.0")), true)
            .await
            .is_err());
        mgr.apply_package(&v2, Some(&item("2.0.0")), true).await?;
        mgr.disable_skill("test").await?;
        let v3 = package("pkg/", "3.0.0", "setup='exit 1'", GOOD);
        let list = mgr.apply_package(&v3, Some(&item("3.0.0")), true).await?;
        assert_eq!(list[0].version, "3.0.0");
        assert!(!list[0].enabled);
        assert_eq!(list[0].triggers.keywords, ["自定义触发词"]);
        assert_eq!(mgr.get_config("test").await?["value"], 42);
        let local = mgr.install_zip_package(&v1).await?;
        assert_eq!(local[0].source, "custom");
        assert!(mgr
            .apply_package(&v2, Some(&item("2.0.0")), true)
            .await
            .is_err());
        mgr.shutdown_all().await;
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn interrupted_swap_restores_original() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xa-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".rollback/test"))?;
        std::fs::write(root.join(".rollback/test/skill.toml"), "old")?;
        std::fs::create_dir_all(root.join("test"))?;
        std::fs::write(root.join("test/skill.toml"), "new")?;
        recover(&root)?;
        recover(&root)?;
        assert_eq!(
            std::fs::read_to_string(root.join("test/skill.toml"))?,
            "old"
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
