# Model Provider 功能保留说明（v0.50.1 合并）

> 2026-12-01。本文档记录将上游 v0.50.1（`c38fc4d0e`）合入 tjx 分支时，**排除上游 model-provider protocol-binding 体系、完整保留 tjx 自研 provider 体系（0.50.0 及之前）** 的设计、代码细节与合并操作过程，供后续升级时复用。
>
> 相关提交：
> - `aa163b425` — Merge upstream v0.50.1 into tjx, excluding model-provider protocol binding
> - `e129e099a` — fix: drop residual upstream provider-binding API from merge resolution（前端残留收尾）
> - 保险分支：`backup/pre-merge-provider-exclusion`

## 一、背景与决策

上游 0.50.1 将 model provider 重写为 **protocol-binding（协议绑定）体系**：一个 provider 配多个按消息协议（`anthropic_messages` / `openai_chat` / `openai_responses` / `gemini`）划分的 endpoint，agent 通过 binding 选择「provider + protocol + model」。tjx 自研体系是 **凭据委托模型**：provider 即 `{name, api_url, api_key, agent_type, model}`，启动/会话时把 base_url、key、model 注入 agent 自身环境，消息协议由 agent CLI 自己决定。

两套体系在数据模型、绑定链路、UI、i18n 上完全不兼容，无法既保留 tjx 功能又接受上游重写。**决策：整体排除上游 protocol-binding，保留 tjx 体系**；上游与 provider 无关的功能（work-task requeue continue-session、personal-agent notice ignore、activity listMore/listLess、timeline loadingOlder、版本号 0.50.1 等）全部保留。

## 二、保留的 tjx provider 体系

### 2.1 总体结构：两套存储并存

| | DB 版（SQLite） | 文件版（`models.json`） |
|---|---|---|
| 存储 | `model_provider` 表 | `<data_dir>/models.json`（可用 `CODEG_MODELS_JSON` 覆盖） |
| 粒度 | 单 provider 绑定**单个 agent_type**（+model） | agent 无关的共享 catalog，有序条目（IndexMap），支持 builtin 克隆/排序/启停 |
| 用途 | **智能体默认绑定**（AgentSetting） | **会话内选择**（composer 的 model-provider-picker）与**设置页** |
| 后端 | `commands/model_provider.rs`、`db/service/model_provider_service.rs` | `commands/model_provider_file.rs` + `models/model_provider_file.rs` |
| 前端签名 | `ModelProviderInfo`（api_url/agent_type/model） | `lib/transport-model-provider-service.ts`、`stores/model-provider-transport.ts` |

`commands/model_provider_file.rs:1` 的模块注释明确了这一设计：「deliberately runs beside the legacy database-backed provider commands. Native Claude/Codex/Gemini provider bindings continue to use those paths; the new agent-independent source uses this ordered, atomic JSON store.」

### 2.2 DB 版：智能体默认绑定

- **实体** `db/entities/model_provider.rs`：表 `model_provider`（id, name, api_url, api_key, agent_types_json, agent_type, model, created_at, updated_at）。
- **模型** `models/model_provider.rs`：`ModelProviderInfo` 对外暴露 `api_key_masked`——`mask_api_key` 为 unicode 安全的前 4 后 4 打码；`agent_type` 为空时回退 `agent_types_json` 首项。
- **服务** `db/service/model_provider_service.rs`：create / update / delete / get_by_id / list_all。
- **命令**（Tauri 与 Web handler 共用的 `_core` 后缀函数）`commands/model_provider.rs`：list / create / update / delete + `list_provider_models_core`（探测 provider 下的模型列表）。update 后计算受影响的 running session（staleness 刷新），返回 `UpdateModelProviderResult { provider, affected_running_sessions }` → 前端「N sessions need restart」toast。
- **迁移**（三个，均保留）：
  - `m20260404_000001_model_provider` — 建 `model_provider` 表
  - `m20260406_000001_agent_setting_model_provider` — `AgentSetting` 增加 `model_provider_id`
  - `m20260518_000001_model_provider_single_type_and_model` — 演进为单 agent_type + model
- **绑定链路**：`AgentSetting.model_provider_id: Option<i32>`（`db/entities/agent_setting.rs:14`，同文件 15 行是 `model_source: String`，区分 native config 与 provider 来源）→ 前端 `acpUpdateAgentEnv(agentType, { enabled, env, modelProviderId })`（`api.ts`，tjx 签名，无 binding 参数）→ launch 时凭据注入 agent env（核心在 `commands/acp.rs`，如 Claude 的 `ANTHROPIC_BASE_URL` + auth token）。Hermes 子系统专用的 key/base_url env 映射表 `HERMES_PROVIDERS` 在 `commands/acp.rs:8162`。
- **投影给前端的字段**（`acp/types.rs:2043-2056` 附近）：
  - `model_provider_id` — 绑定的 provider；
  - `model_source: String` — 模型来源选择（native config vs provider）；
  - `model_provider_api_types: Vec<String>` — 该 agent 可消费的 API 家族，设置页/composer 用它过滤 provider 列表；custom agent 用 verified env contract 固定（如 glm-acp-agent 仅 Chat Completions，qwen-code 无需声明）；
  - `claude_model_picker: Option<Vec<String>>`（2045 行）— Claude 未绑 provider 时注入的 `/model` picker 项。

### 2.3 文件版：共享 catalog（models.json）

- **后端**：`commands/model_provider_file.rs`（命令层）+ `models/model_provider_file.rs`（读 `read_models_file` / 原子写 `write_models_file`、`mask_api_key`、`ModelProviderRecord`、builtin 定义）+ `web/handlers/model_provider_file.rs`。写入用 `MODEL_PROVIDER_FILE_LOCK`（tokio Mutex）串行化 + 原子替换，保证有序性和崩溃安全。
- **路由**（`web/router.rs:2169-2205`，注释「File-based model provider settings page, Tauri commands mirrored by handlers」）：`/model_provider_list`、`/model_provider_builtin_list`、`/model_provider_create`、`/model_provider_update`、`/model_provider_delete`、`/model_provider_set_enabled`、`/model_provider_reorder`、`/model_provider_clone_builtin`、`/model_provider_probe`、`/model_provider_test`。
- **变更事件**：`MODEL_PROVIDERS_UPDATED_EVENT = "model-providers://updated"`（`commands/model_provider_file.rs:25`），前端据此刷新。
- **API 家族过滤**：`model_provider_api_types(agent_type)`（`commands/model_provider_file.rs:52`）——ClaudeCode → `anthropic_messages`；Codex → `openai_responses`；Gemini → `google_generative_ai`；OpenCode/Pi/KimiCode → `openai_completions` + `openai_responses` + `anthropic_messages`。
- provider id 格式约束：`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`。

### 2.4 会话级选择与启动注入

- **会话内持久化**（composer 里选了哪个 provider/model）：`db/entities/conversation.rs:82-84` — `model_provider_id: Option<String>`（字符串 id，注释明确「Provider id from the shared `models.json` catalog … because the catalog is file-backed」）+ `model_provider_model_id: Option<String>`。
- **启动注入** `commands/model_provider_launch.rs`（「Phase 4 — launch adapters」）：把会话的模型选择在 spawn 时投影进 agent 进程，两条机制、均不触碰用户真实配置文件：
  1. **Env-only** — agent 进程直接读启动环境变量（Claude Code、Gemini、Grok、DeepSeek、CodeBuddy、Kimi Code 的 OpenAI-completions 模式），零文件写入；
  2. **空 session workspace** — 需要结构化配置文件的 agent（Codex、Pi、OpenCode、Cline、Hermes、Kimi Code 其他 API 家族）：在 `<data_dir>/model-provider/` 下按 (agent, conversation) 新建目录、写入最小 provider 配置、把 agent 的 config-home 环境变量指向它；resume 复用，会话删除时移除。
- **前端会话 picker**：`components/chat/model-provider-picker.tsx`（+ 同名测试）。

### 2.5 模型列表探测

- 文件版 catalog：`acp/provider_models.rs` — 按三种协议探测「fetch models」：OpenAI `GET {base}/models`（Bearer, `data[].id`）；Anthropic `GET {base}/v1/models?limit=1000`（base 已带版本号时用 `{base}/models`；`x-api-key` 或 Bearer + `anthropic-version`，按 `has_more`/`last_id` 翻页）；Gemini `GET {base}/v1beta/models?pageSize=1000`（`x-goog-api-key`，`models[].name` 去掉 `models/` 前缀，按 `nextPageToken` 翻页）。Codex 读整目录，走 `acp::codex_endpoint_catalog`。
- DB 版：`commands/model_provider.rs` 的 `list_provider_models_core`。
- 连通性测试：`/model_provider_probe`、`/model_provider_test`（file 版）；DB 版 `_core` 内含探测。

> 注意：tjx 的「协议感知」只存在于**模型列表探测**这一层；绑定与启动层面始终是凭据注入，与上游的 protocol-binding 是两回事。

### 2.6 前端结构与类型

- **设置页**：`src/app/settings/model-providers/page.tsx` → `components/settings/model-provider-settings.tsx`（`useModelProviderService` + `ModelProviderEditor` + `BuiltinProviderPicker`）；配套 `model-provider-editor.tsx`、`provider-models.tsx`、`model-provider-model-row.tsx`、`builtin-provider-picker.tsx`。
- **状态与传输**：`stores/model-provider-transport.ts`、`hooks/use-model-providers.ts`、`lib/transport-model-provider-service.ts`、`lib/model-provider-service.ts`、`lib/model-provider-capabilities.ts`。
- **类型**（`src/lib/types.ts`，tjx 版）：
  - `ModelProviderInfo` — `api_url` / `agent_type` / `model`（无 endpoints/models/preset_id/bound_agents）；
  - `MODEL_PROVIDER_AGENT_TYPES = ["claude_code", "codex", "gemini"]`；
  - `UpdateModelProviderResult { provider, affectedRunningSessions }`；
  - Claude 的模型选择 `ClaudeProviderModel`：`main`、`reasoning`、`haiku`、`sonnet`、`opus`、`fable`、`customOption`（对应 `ANTHROPIC_CUSTOM_MODEL_OPTION` 环境变量）及若干 picker 项；
  - Codex 用 `CodexModelConfig { customs, excludedOfficials?, default?, catalog? }`；gemini 与其他 agent 为纯字符串。
- **API 客户端**（`src/lib/api.ts`，tjx 签名）：`createModelProvider({ name, apiUrl, apiKey, agentType, model? })` / `updateModelProvider({ id, name?, apiUrl?, apiKey?, agentType?, model? })` / `listModelProviders()` / `listProviderModels(...)`；`acpUpdateAgentEnv` 的第三个参数是 `modelProviderId?: number | null`。

### 2.7 i18n

10 种语言的 `src/i18n/messages/*.json` 全部保留 tjx 版区块：
- `ModelProviderSettings.*` — 含 `apiUrl`、`claudeMainModel`、`claudeCustomModelOption` 等 tjx 专属键；
- `AcpAgentSettings.modelProviderHint` / `selectModelProvider` / `noModelProviderAvailable`（tjx 文案「No model provider configured for this agent. Go to Model Provider Settings to add one.」）/ `modelProviderSourceHint` / `nativeConfigSource`。

## 三、与上游 0.50.1 protocol-binding 体系的设计对照

| 维度 | 上游 0.50.1（被排除） | tjx（保留） |
|---|---|---|
| Provider 数据模型 | `ModelProviderInfo { endpoints, models, preset_id, bound_agents }` | `ModelProviderInfo { api_url, agent_type, model }`（DB）；catalog 条目（文件） |
| 协议 | `ProviderProtocol`（anthropic_messages / openai_chat / openai_responses / gemini）枚举 + `PROVIDER_PROTOCOLS` 常量 | 无协议绑定；仅模型探测有协议分支（见 2.5） |
| Endpoint | `ProviderEndpoint { protocol, baseUrl }`，一 provider 多 endpoint | 单 `api_url` |
| 绑定 | `ProviderBoundAgent { agentType, protocol, … }` + `acp_update_agent_env` 的 `binding { protocol, model }` | `AgentSetting.model_provider_id: Option<i32>` + `acp_update_agent_env` 的 `modelProviderId` |
| 输入 | `ModelProviderInput { apiKey, endpoints, models?, presetId? }` + preset 系统（`lib/provider-presets.ts`） | `createModelProvider({ name, apiUrl, apiKey, agentType, model? })` |
| agent 侧 | binding 写入 agent 配置，agent 按协议路由 | 启动时 env 注入 / 空 workspace 注入，agent CLI 自己说协议 |
| UI | 重写的 `model-provider-dialog.tsx`（+test） | `model-provider-settings.tsx` + `model-provider-editor.tsx` 系 |
| 错误码 | `provider_endpoint_missing`（「The bound model provider has no OpenAI Responses endpoint.」） | 无此错误面 |
| 模型字段 | `ProviderModelEntry { id, name?, contextWindow? }` 列表存库 | Claude `ClaudeProviderModel` 多槽位 / Codex `CodexModelConfig` catalog / 其余字符串 |

## 四、被排除的上游内容清单（下次升级当 checklist 用）

**Rust 侧（上游新增文件，整体删除）**：
- `src-tauri/src/acp/provider_binding.rs`
- `src-tauri/src/acp/antigravity_gateway.rs`
- `src-tauri/src/db/migration/m20261130_000001_model_provider_protocols.rs`
- 错误码 `provider_endpoint_missing`

**前端侧（上游新增/重写文件）**：
- `src/components/settings/model-provider-dialog.tsx`（+ `.test.tsx`）
- `src/lib/provider-binding.ts`（+ `.test.ts`）
- `src/lib/provider-presets.ts`
- `src/components/settings/antigravity-model-levels.tsx`

**上游对共享文件的 provider 改写（取 tjx 版，即 ours）**：`commands/model_provider.rs`、`acp/types.rs`、`db/entities/conversation.rs`、`db/entities/agent_setting.rs`、`src/lib/api.ts`、`src/lib/types.ts`、10 个 `src/i18n/messages/*.json` 等 17 个文件在合并时重置为 tjx 版，再手工加回上游的非 provider 功能。

**保留但与 protocol-binding 无关的 antigravity 内容**（tjx 原有，勿误删）：`parsers/antigravity.rs`（+ `background.rs`/`failure.rs`，会话文件解析）、`acp/antigravity_login.rs`（登录流）、`components/settings/antigravity-config-panel.tsx`、`components/message/antigravity-tool-cards*`。

## 五、合并冲突处理细节

1. **15 个 provider 专属冲突**：13 个取 ours（tjx 版），2 个整文件删除（上游新增的 protocol 文件）。
2. **`work_task/engine.rs`** 取上游（任务引擎重写，与 provider 无关）；**`work_task_service.rs`** 取上游 6 参数 requeue（`continue_session` 新参数，非 provider 功能）；**`personal_agent/tests.rs`** 取上游测试。
3. **10 个语言 JSON**：恢复 tjx `ModelProviderSettings` 区块与文案，删除上游 protocol 键（`provider_endpoint_missing`、presets 相关等）。
4. **`api.ts` / `types.ts`**：恢复 tjx 版签名后，手工加回上游非 provider 功能——`personalAgentNoticeIgnore`、`workTaskRequeue` 的 `continueSession`、`RowNotice.updated_at`、`PersonalAgentActivity.ignored_cards`。
5. **静默自动合并的 17 个 provider 文件**逐一重置为 tjx 版（git 自动合并会把上游 provider 改写悄悄带进来）。
6. **残留审计**：grep `ProviderProtocol` / `ProviderEndpoint` / `binding` / `provider_endpoint_missing` 等，确认剩余命中均为 tjx 版已有内容；首次提交后前端仍漏了 protocol 类型与 binding 签名（api.ts 的 `ProviderBindingArgs`、types.ts 的 `ProviderProtocol` 系列、i18n protocol 文案），由收尾提交 `e129e099a` 清除。
7. **验证**：`cargo check` 双模式（tauri-runtime 默认 + `--no-default-features --features server-bin`，均 `-j8`）、`pnpm build`、release 构建 `target/release/codeg-server`（v0.50.1）；`src-tauri/.cargo/config.toml`（`jobs = 8`，本地未提交）为本次压低构建负载所加。

## 六、注意事项与后续

- **`cbd479e7e` 未移植**：上游修复「`AGY_LLM_GATEWAY_*` strip」依赖被删除的 antigravity_gateway 体系，未随本次合并带入。若未来引入上游 protocol-binding，需重新评估该修复。
- **下次升级**：沿用第四节 checklist 排除 protocol-binding 文件；共享文件冲突先取 ours 再手工移植上游非 provider 功能；前端注意 api.ts / types.ts / i18n 三处的静默残留（本次就是靠二次审计 + `e129e099a` 收尾的）。
- **功能验证**：合并后 0.50.1 构建上人工回归通过——尤其 provider 功能（智能体选供应商、会话内选模型）按 0.50.0 行为正常。

## 七、v0.50.2 合并记录（2026-12-01）

- 合并提交 `cb09553fc`（上游 v0.50.2 = `7b19e7c95`，23 commits / 86 files），保险分支 `backup/pre-merge-v0.50.2`（= `6f9dc283c`）。
- 上游 0.50.2 改动集中在 antigravity 会话解析/管理端卸载、agent-selector 拖拽排序、mobile 标签页、personal-agent UI，**完全未触碰 provider 体系**：本次合并零冲突，第四节 checklist 一条都未命中，无需任何排除操作。
- 残留审计照常执行（`ProviderProtocol` / `ProviderEndpoint` / `provider_endpoint_missing` / `model-provider-dialog` 等关键词）：仅剩 tjx 自有的 `TomlEdit::ProviderEndpoint`（`acp/codex_catalog_commit/`、`commands/codex_catalog.rs`），通过。
- 验证：`cargo check` 双模式（-j8）、`pnpm build`、release `codeg-server`（server-bin，-j8，tmux 内 14m01s）全部通过，产物确认为 0.50.2；provider 关键点抽查（HERMES_PROVIDERS、`model_provider_api_types`、i18n `ModelProviderSettings`、`MODEL_PROVIDER_AGENT_TYPES`、`modelProviderHint`）全部在位。
- 经验：0.50.1 的排除清单是针对上游那次 provider 重写的专项操作；0.50.2 证明上游并非每次升级都带 provider 变更。后续升级先按第三节对照表 + 第四节 checklist 预检上游 diff（`git log --stat` 扫 provider 关键词），命中才动手，未命中直接常规合并。

## 八、语音输入功能全平台移除（2026-12-03）

应需求，语音输入（whisper 转写 + sherpa-onnx 流式识别）从**所有平台**移除——桌面版与服务器版均不再包含。采用 feature 门控而非删码：`voice-stream` feature 定义保留在 `src-tauri/Cargo.toml`，但**不再被任何默认构建启用**（已从 `tauri-runtime` feature 列表移除），显式 `--features voice-stream` 可随时恢复。

**后端改动**（全部挂进既有 `voice-stream` 门控）：

- `Cargo.toml`：`tauri-runtime` 不再携带 `voice-stream`；feature 定义与注释更新。
- `commands/mod.rs` / `web/handlers/mod.rs`：`pub mod voice`（whisper）与 `pub mod voice_stream`（流式）均 `#[cfg(feature = "voice-stream")]`。
- `web/router.rs`：whisper 三路由（`/voice_transcribe`、`/voice_status`、`/voice_ensure_ready`）从主 builder 链移入文件末尾既有的 cfg'd 扩展块（`#[cfg]` 不能出现在 builder 链中间——参见提交 `18158aed2` 的先例），`VOICE_BODY_LIMIT` 常量一并挪入块内。feature 关闭时四块语音代码全部不编译、路由不注册、sherpa-onnx 不链接。
- `lib.rs`（`mod tauri_app`）：导入拆为独立的 `#[cfg(feature = "voice-stream")] use crate::commands::{voice as voice_commands, voice_stream as voice_stream_commands};`；`generate_handler!` 列表内的 9 个语音命令逐条加 `#[cfg]`——tauri-macros（2.7.3）的 `CommandDef` 解析支持每条目 outer attributes 并把它们带到生成的 match arm 上，因此无需复制整条注册列表。

**前端改动**：仅从 composer 移除 `<ComposerVoiceButton>` 的使用、import 与配套回调（`message-input.tsx`）；组件 `composer-voice-button.tsx`、`lib/voice-input.ts`、`api.ts` 语音函数及其测试**保留在树里**（上游合并友好，不再被渲染就不会调用死端点）。

**下次上游合并注意**：上游若带语音相关提交（voice / whisper / sherpa / ComposerVoiceButton 关键词），**不要恢复**——按本节模式保持门控；`voice-stream` 仍不出现在任何 feature 组合中。

## 九、Pi 供应商 workspace 补 `input` 字段（2026-12-06）

**问题**：模型供应商启动的 pi 会话里，模型看不到用户发的图片（thinking 反复出现"看不到图"），跨供应商（ark、Magpie 等）复现；用户原生 `~/.pi/agent` 配置不受影响。会话 jsonl 里图片块（base64）一直在，说明 pi 存了图但没发给模型。

**根因链**：

- `commands/model_provider_launch.rs` 的 `write_pi_workspace` 生成 pi 专用 `models.json` 时，model 条目只写 `compat`/`id`/`name`/`reasoning`，**漏写 `input`**——尽管 `selection.model.input` 就在手边（`commands/acp.rs` 注入 `CODEG_MODEL_INPUT` 用的正是这个字段）。
- pi（`@earendil-works/pi-coding-agent`）对没有 `input` 声明的模型默认按纯文本处理：bundle 内 `input: definition.input ?? ["text"]`；随后 transform-messages 的 `downgradeUnsupportedImages` 在 `!model.input.includes("image")` 时把消息里的 image 块替换为 `"(image omitted: model does not support images)"` 占位文本（tool 结果用 `"(tool image omitted: ...)"`），模型只看到占位符。
- 磁盘实证：`~/.local/share/codeg/model-provider/pi/<会话id>/models.json` 所有 model 条目均无 `input` key。

**修复**：

- `write_pi_workspace`（`commands/model_provider_launch.rs:605` 附近）的 model 条目补 `input` 数组：`selection.model.input.iter().map(|kind| Value::String(kind.as_str().into()))`（`ModelInputKind::as_str()` = `"text"`/`"image"`，`models/model_provider_file.rs:52`），与 `CODEG_MODEL_INPUT` 注入同源，保证两条链路永远一致。
- 测试 `pi_workspace_writes_settings_auth_models` 增加断言 `p["models"][0]["input"] == ["text","image"]`。

**保护要点**：这是 tjx 侧对 pi workspace 投影的本地修复，上游没有此逻辑。上游合并时若 `model_provider_launch.rs` 冲突，`write_pi_workspace` 中 model 条目的 `input` 字段必须保留；同理，给其他 agent 新增 workspace 投影（opencode/cline/hermes 等）时也不要丢模型能力声明（`input`/`reasoning` 等），否则会以"上游没写"为由被静默合并掉。

## 十、OpenClaw / MiniMax Code / Command Code 供应商绑定修复与 mcode 凭据调查（2026-12-06）

**问题**：三个新支持的 agent（OpenClaw、MiniMax Code、Command Code）在对话里选择模型供应商后无法建立会话：OpenClaw 报 `ACP protocol error: ... ACP bridge failed: Client credential migration is incomplete or stale; run openclaw doctor --fix`；MiniMax Code / Command Code 报「无法建立会话：没有可用的登录凭据。请在设置 → 智能体 → … 中重新登录」（i18n `agentAuthRequired`，`src/i18n/messages/zh-CN.json:3538`，转发自 ACP `auth_required`）。

### 10.1 OpenClaw：`models[].name` 缺失导致 schema 致命校验错

**根因链**：

- `commands/model_provider_native_config.rs` 的 `openclaw_model_entry` 生成 OpenClaw `models[]` 条目时，`name` 为空就**不写**该字段；而 OpenClaw 的模型 schema 中 `models[].name` 是**必填**字符串 → 写盘的 `openclaw.json` 校验失败 → ACP bridge 拒绝启动。
- 报错文案**误导性极强**：提示「run openclaw doctor --fix」（credential migration），但真实根因是 schema 校验；`openclaw doctor --fix --non-interactive` 也修不了（无迁移项，结尾 `Doctor blocked`）。诊断入口应是 `openclaw doctor --lint`。
- 同文件相关约束：`models` 必须是**数组**而非对象（gateway 报 "expected array, received object"），代码注释（`model_provider_native_config.rs:309` 附近）已说明。

**修复（代码 + 存量配置双保险）**：

1. 代码：`openclaw_model_entry`（`commands/model_provider_native_config.rs:319-330`）改为**无条件写 `name`**：`non_empty(model.name.as_deref()).unwrap_or(&model.id)`——name 缺失时回退用 model id，杜绝再写出缺 `name` 的配置。
2. 存量配置：历史写盘的坏配置手动用 jq 给 `~/.openclaw/openclaw.json` 中 `codeg-*` provider 的 `models[]` 条目补 `"name": "<模型id>"`（备份 `~/.openclaw/openclaw.json.bak-doctorfix`）。修后 `openclaw doctor --lint` 致命错清零，只剩 2 条既有 warning（browser relay 旧版认证、apiKey 明文提示；后者可选 SecretRef 加固，暂不改）。

### 10.2 MiniMax Code：无代码可修，凭据走官方 API key 或 OAuth

- `mcode provider list` 三来源：`minimax_oauth` active（managed login，无登录态→报错根源）、`minimax_api` enabled no key、`custom_provider:codeg-*` enabled 有 key（tjx 注入的方舟凭据）。
- **关键结论**：`mcode provider use <source>` 只接受 `token-plan` / `api-key`；custom provider 不能作为 MiniMax 凭据来源——**绑定方舟 custom provider 的会话同样绕不过 MiniMax 官方凭据检查**，故代码侧无可修点。
- 官方凭据环境变量映射（源码 `chunks/chunk-BPRXRI4W.js`）：`minimax → MINIMAX_API_KEY`（国际区）、`minimax-cn → MINIMAX_CN_API_KEY`（国内区）。
- `mcode provider set-minimax-key --api-key-env <名>` 把当时环境变量里的 key **持久化**保存并选中（源码 `chunks/provider-command-MKFDOYFC.js`：`application.setMiniMaxApiKey` → "MiniMax API Key saved and selected."），之后不再依赖 shell 环境 → 对 systemd 服务环境同样生效。
- 缓解措施：`~/.bashrc`（MiniMax PATH 段落后）已加注释状态的 `MINIMAX_API_KEY` / `MINIMAX_CN_API_KEY` 配置骨架与操作指引。用户二选一：填官方 key 后 `source ~/.bashrc && mcode provider set-minimax-key --api-key-env MINIMAX_API_KEY`；或交互式 `mcode login`。

### 10.3 Command Code

Command Code 适配器 env 注入修复已随本批落地，回归测试 `command_code_adapter_injects_sign_in_and_reference_keys`（`commands/model_provider_native_config.rs` 测试区）锁定该行为。

### 10.4 验证

`cargo test --no-default-features --features server-bin --bin codeg-server --lib`（model_provider 过滤）86 通过 / 0 失败；`cargo clippy --no-default-features --features server-bin --bin codeg-server -- -D warnings` 通过；`CARGO_BUILD_JOBS=8 pnpm buildall`（debug）EXIT_CODE=0，产物 `src-tauri/target/debug/codeg-server` / `codeg-mcp` 已核对。Rust 侧修复需 `sudo systemctl restart codeg` 才对运行中的服务生效。

### 10.5 保护要点

- **`openclaw_model_entry` 必须无条件写 `name`**（回退 id）。上游合并/重构时不要退回「name 为空就不写字段」的写法，否则 OpenClaw schema 校验致命错复现；`models` 必须保持数组形态。
- OpenClaw 报「credential migration / run openclaw doctor --fix」≠ 真的是凭据迁移问题——先跑 `openclaw doctor --lint` 看 schema 校验，再决定动不动凭据。
- mcode 的 custom provider 不能替代 MiniMax 官方凭据；「没有可用的登录凭据」类报错在 mcode 侧修，走 `set-minimax-key` 或 `mcode login`，别在 codeg 侧找注入点。
- `~/.bashrc` 中 mcode 凭据环境变量的注释骨架保留，是官方 api-key 路线的操作指引。
