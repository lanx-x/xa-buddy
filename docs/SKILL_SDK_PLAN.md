# Rust 技能 SDK 重构计划

**状态：待实施。** 本文记录开发体验和迁移步骤。示例是目标 API。当前可用接口见[技能开发指南](SKILL_DEV_GUIDE.md)，跨语言 HTTP 契约见[通信协议](PROTOCOL.md#二xa-server--本地-skill-子进程协议)。

## 目标和边界

普通技能开发者只写业务函数和注册代码，无需知道监听地址、鉴权头、音频令牌或请求关联规则。只有选择提供自定义 HTTP API 的开发者需要接触路由和请求参数。Python、Go 等实现仍可直接使用 HTTP。

保持一种开发方式。入口使用 `#[xa_skill]`，按需注册函数。移除 `SkillHandler`、通用 `Context` 和根据调用场景改变行为的 `ctx.action()`。业务 API、参数、返回数据及 UI 由技能定义，不增加 Command、Query、前端 SDK 或自动生成面板。

## 验收样例

以 WoL 为例。配置类型、主机匹配、发包路径选择和魔术包构造归技能。以下示意省略业务类型和配置管理路由。

```rust
use xa_skill_sdk::prelude::*;

#[xa_skill]
async fn main() -> Result<()> {
    Skill::new()
        .config::<WolConfig>()
        .on_voice(handle_voice)
        .api(routes)
        .run()
        .await
}

async fn handle_voice(req: Voice, config: Config<WolConfig>) -> Result<Option<Vec<Action>>> {
    let Some(host) = config.find_host(&req.text) else {
        return Ok(None);
    };
    Ok(Some(vec![
        host.wake_action()?,
        Action::speak(format!("已向{}发送唤醒信号", host.name)),
    ]))
}

fn routes() -> Router {
    Router::new().route("/wake", post(wake))
}

async fn wake(
    executor: Executor,
    config: Config<WolConfig>,
    Json(params): Json<WakeParams>,
) -> Result<Json<ExecutionResult>> {
    let host = config.host(&params.host_id)?;
    let result = executor.execute(&params.device_id, vec![host.wake_action()?]).await?;
    Ok(Json(result))
}
```

同一个 `wake_action()` 只构造 `send_udp`。语音路径返回意图，手动路径等待服务端执行结果。SDK、server 和 agent 均无需认识 WoL。

## 函数注册与 HTTP 对应关系

| 注册项 | 输入 | 输出 | 对应接口或生命周期 |
| --- | --- | --- | --- |
| `.on_voice(f)` | `Voice` | `Option<Vec<Action>>` | `POST /invoke/voice` |
| `.on_media(f)` | `MediaEvent` | `Option<Action>` | `POST /invoke/media` |
| `.on_event(f)` | `Event` | `Vec<Action>` | `POST /invoke/event` |
| `.on_config_change(f)` | 新配置快照 | `()` | `POST /config/reload` |
| `.api(routes)` | 自定义提取器及 Axum 参数 | 业务定义 | `/api/*` |
| `.background(f)` | 已注册的依赖 | `()` | 跟随进程启动、取消和退出 |
| `.on_cron(id, f)` | `Cron` | `Option<(DeviceId, Vec<Action>)>` | `POST /invoke/cron` |

处理函数可返回 `T` 或 `Result<T>`。结构化日志记录原因链、技能 ID、设备和本次调用的关联字段。语音回调返回 `None` 对应 `{"handled":false}`，`Some(vec![])` 对应 `{"handled":true}`，非空列表对应 `{"handled":true,"actions":[...]}`。无需引入 Reply 或 Noop。媒体回调只能返回一个 `play_media` 或 `None`，失去焦点时只能返回 `None`。事件的空数组、媒体和定时任务的 `None` 都映射为 `{"actions":[]}`。业务提示与运行错误分开处理。

服务端按清单派发 Cron，Event 绑定来源音箱。两类回调的非空动作都要求主动权限并遵守勿扰。后续迁移日程技能时，将提醒检查也声明为 Cron，删除对应进程内循环，避免重复触发。

## 依赖和执行权限

- 用 Rust trait 和参数元组实现函数签名匹配。按回调类型限制可提取的能力，缺少配置或状态注册时在启动阶段给出可定位的错误。
- `Config<T>` 提供调用期间一致的配置快照、默认值、校验和显式更新。SDK 写入时串行化修改，原子替换文件，成功后发布新快照。重载失败保留上次有效内存配置，报告错误。启动时直接加载，避免依赖 server 已完成技能注册。
- `State<T>` 共享进程内业务状态，队列等可变数据由业务维护并发一致性。按需提供 `Devices`、`Triggers`、`HttpClient`。访问外部服务的客户端不得自动携带内部凭据。
- `Executor` 供自定义 API 和后台任务显式提交动作。语音与媒体回调不注入它。服务端依据技能实例验证 `proactive` 和具体动作权限，统一执行勿扰策略。类型约束只帮助避免误用。
- 同一技能的手动操作和后台任务共享主动权限。没有 `Panel`、`Notifier` 或临时面板令牌。此项依赖[协议中的权限迁移](PROTOCOL.md#26-稳定范围与实施差异)。
- 目标接口为 `executor.execute(device_id, Vec<Action>)`，一次提交一组有序动作。当前 HTTP 主动接口仅接受单个 `action`，批量提交需先升级服务端接口，明确失败位置、部分成功和中止语义。SDK 不循环发送多次请求。

## 动作、音频与媒体

| 开发接口 | 行为 |
| --- | --- |
| `Action`、`Vec<Action>` | 构造单项或有序动作，复用协议名称、字段和校验 |
| `.expect_reply()`、`.expect_reply_for(duration)` | 仅用于语音响应最后一项 `Action::speak` 或 `Action::play_audio`，分别生成 `"expect_reply":{}`（默认等待 10 秒）或 `"expect_reply":{"timeout_secs":30}`（以 30 秒为例） |
| `Audio::url(...)`、`Audio::file(...)` | 对应 URL 和包内文件，URL 可显式选择 `.direct()` |
| `Audio::bytes(...)`、`Audio::stream(...)` | 均映射到私有流 ID，SDK 托管鉴权、容量、过期和回收 |
| `Some(Action::play_media(...))`、`None` | 业务选曲，SDK 关联媒体编号，server 校验焦点和播放代次 |

SDK 将追问意图附在对应动作上，提交前验证位置与回调类型。服务端负责等待播报、开麦和超时，SDK 无需阻塞等待下一轮。例如：

```rust
async fn on_voice(req: Voice) -> Option<Vec<Action>> {
    match (req.in_session, req.text.as_str()) {
        (false, "这瓜保熟吗") => Some(vec![
            Action::play_audio(Audio::file("seg1.mp3")).expect_reply(),
        ]),
        (true, "我问你这瓜保熟吗") => Some(vec![
            Action::play_audio(Audio::file("seg2.mp3")),
        ]),
        _ => None,
    }
}
```

可重复读取的数据支持 HEAD、Range 和重读。一次性流的 HEAD 不得先消耗正文。为未被读取的资源设置回收期限，不在固定短超时后切断已建立的长媒体流。媒体回调处理前按设备与媒体会话检查队列归属，避免旧事件修改新队列。预留编号和播放确认分开记录。

## 实施清单

1. [ ] 先按 HTTP 契约固定测试样例，完成技能级授权收敛。验证无 SDK 的 Python 技能仍能调用。
2. [ ] 保留 `xa-skill-protocol` 作为传输类型。由 `xa-skill-sdk` 提供运行时、提取器、返回值、错误和测试工具。新增 `xa-skill-macros` 实现入口及配置派生宏，由 SDK 重导出。
3. [ ] 托管环境变量、监听、健康检查、双向鉴权、配置、触发词同步、日志关联和优雅退出。提供无需监听端口的 `SkillTest`，覆盖缺失依赖、回调失败、权限不足和配置重载。
4. [ ] 迁移 Echo 和 WoL。验证 WoL 移除手写监听、鉴权、健康检查及文件读写，保留现有面板功能、服务端直发与音箱代发。
5. [ ] 迁移 Schedule、Webhook、Music、Radio、LLM。验证提醒遵守勿扰、原始音频响应只请求一次、切歌和恢复不会串台。用 Gua 验证跨语言两轮音频对话。
6. [ ] 删除旧开发入口与重复基础设施，同步 SDK 示例和开发指南。运行两仓库测试、构建、模拟音箱集成测试。发布外部技能前将本地 SDK 路径换成已发布的 Git 修订并刷新锁文件。

拆分阶段时保持每个可交付版本可构建。移除旧接口和迁移对应调用方应在同一批变更内完成。
