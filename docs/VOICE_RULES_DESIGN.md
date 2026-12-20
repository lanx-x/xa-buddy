# 规则与编排设计

「规则与编排」(`rules`) 的每条启用规则就是「关键词/正则触发条件 + 有序步骤列表」。步骤可以调用其他已安装技能、发送 HTTP 请求或执行内置动作。见[配置示例](SKILL_DEV_GUIDE.md#使用语音规则)。

## 配置结构

```json
{
  "id": "game-mode",
  "name": "打游戏",
  "enabled": true,
  "keywords": ["我要打游戏"],
  "regex": [],
  "steps": [
    {"type": "invoke_skill", "skill_id": "wol", "text": "唤醒台式机"},
    {
      "type": "http_request",
      "method": "POST",
      "url": "http://192.168.1.10/api/monitor/input",
      "headers": {"Content-Type": "application/json"},
      "body": "{\"input\":\"hdmi1\"}",
      "timeout_ms": 5000,
      "response_mode": "ignore"
    }
  ]
}
```

## 匹配与预览

- 首轮按列表顺序匹配已启用规则，关键词或正则任一命中即可，只执行第一条命中的规则。
- 「规则测试」只展示命中规则和替换模板变量后的预期步骤，不操作音箱，也不会发送 HTTP 请求。
- 规则编辑表单不显示规则 ID；新建时自动生成内部唯一 ID，编辑时保留原 ID。规则列表和提示文案只展示规则名称。

## 步骤执行

- 所有步骤保存前校验数量、字段、动作顺序；`invoke_skill` 和 `http_request` 需要为 `rules` 授予 `compose` 权限。
- 模板变量支持 `{{text}}`、`{{device_id}}`、`{{dialog_id}}`、`{{session_id}}`、`{{in_session}}`、`{{voiceprint_name}}` 与 `{{match.1}}` 等正则捕获组，用于文字、HTTP 地址、请求头/请求体及调用技能的指令文本。
- `invoke_skill` 必须显式指定运行中的目标技能；服务端先展开并校验目标动作（展开后的叶动作总数上限 32）再按顺序执行。目标使用自己的实例密钥、媒体预留编号和权限授权；目标未接管、不存在、调用失败或动作无效时整条规则失败，停止后续步骤。不允许嵌套 `invoke_skill`；目标技能只有在整条展开序列最后一步才可以返回 `expect_reply` 并接管后续追问问会话。
- `delay` 使用 `duration_ms`（1～60000 毫秒）暂停后续步骤后再继续执行。
- `http_request` 在服务端按步骤位置执行：前一个动作完成后才发送请求。`method` 默认 `POST`，`url` 仅允许 HTTP/HTTPS，可带 `headers`、`body`、`timeout_ms`（500～60000ms，默认 10000）、`retries`（0～5 次，默认 0）和 `response_mode`（`auto`/`ignore`，默认 `auto`）。网络失败、超时或非 2xx 会按递增退避重试。
  - `response_mode = "ignore"`：只要求 HTTP 2xx，忽略响应体。
  - `response_mode = "auto"`（默认）：`text/plain` 等文本响应转为当前位置的 `speak`；`application/json` / `*+json` 解析为单个动作或 `{"actions":[...]}` 并插入当前位置执行；`audio/*` / `application/octet-stream` 转为当前位置的 `play_audio`；`204` 或空响应无输出。
  - HTTP 响应转出的动作不能包含 `expect_reply`、`invoke_skill`、`http_request`；音频只允许服务器中转的 HTTP(S) URL；`send_udp` 需在 HTTP 步骤显式开启 `allow_udp`。播放媒体、恢复、停止只能位于整条规则最后。
  - 重试耗尽、未知响应类型、响应动作无效或超出数量/顺序限制时立即终止整条规则，不执行后续步骤。
- 整条展开后的步骤序列共享 180 秒总执行预算；扣除延迟和 HTTP 重试后仍超出预算会终止执行。
- 定时任务、事件/媒体回调和主动动作接口不允许 `invoke_skill` 或 `http_request`；HTTP 步骤的响应动作也禁止调用技能或继续发送 HTTP 请求。

## 音频中转

音箱只从 xa-server 的 `/audio/reply/{token}` 取音频。服务端负责校验 URL 来源、创建临时中转地址并转发 Range/HEAD，播放结束、取消或过期后回收令牌。对话中的每段 `play_audio` 单独登记播放编号，等待匹配结束事件后再继续。播放媒体放在整条步骤最后，由服务端管理媒体会话。
