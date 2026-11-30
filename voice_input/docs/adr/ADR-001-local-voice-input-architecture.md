# ADR-001 — 本地语音输入工具架构(自用 / OI agent 可调)

- **状态**:Proposed(待用户拍板)
- **日期**:2026-07-02
- **作者**:Claude + 用户讨论落定

## 1. 背景与动机

### 1.1 真实痛点

- 用户使用闪电说(Shandianshuo)做桌面语音输入,但「长按帮我说」功能走云端大模型,**有隐私泄漏面**。
- 用户运行 Open Interpreter (OI) agent,**OI 不会触发闪电说**——需要本地语音输入能力既给「人」用,也给「OI」调用。
- 范围限定:**自用**。仅 Windows 平台。

### 1.2 项目边界(显式声明)

| 在范围 | 不在范围 |
|---|---|
| 本地 ASR(语音 → 文本) | 训练 / 微调 ASR 模型 |
| 注入文本到当前光标 | 真输入法(TSF/IME 完整形态) |
| 给 OI agent 的语音输入通道 | 给 OI agent 的语音输出之外的 IO 通道 |
| 「人在场」场景切换 | 自动生物特征采集(摄像头/人脸) |
| Windows SAPI 本地 TTS | 高质量云端 TTS / 本地神经网络 TTS |

**不在范围的事有更激进的方案,但本 ADR 不动**。**触发再讨论**的条件见 §6。

### 1.3 现有代码现场(必须知道的「过去式」)

用户在 `C:/Users/Administrator/voice_agent/` 下已有 **935 行 daemon.py**(2026-07-02 创建),该 daemon:

- 走 **STEPFUN 云端全栈**:ASR 走 `step-asr-1.1`,LLM 走 `step-3.7-flash`,TTS 走 `stepaudio-2.5-tts`(后废弃改 BAILIAN)。
- 写明「Phase 1 MVP,7 层架构,Phase 2 接 OI 增强器」。
- 读取 Windows 注册表 `STEPFUN_API_KEY`、`STEPFUN_BASE_URL`。

**新方案 ≠ 在 voice_agent/ 上演进**。理由:

1. 旧 daemon 是 **云端优先**,新方案是 **本地优先**——**架构相反,演进只会越改越乱**。
2. 旧 daemon 没显式做 OI 解耦、没显式做「人在场」感知、没显式做静音防回声——这三条新方案全是硬约束。
3. **新目录更干净**,旧 daemon 退役后归档(不删除,作为历史参考)。

旧 daemon **不会被本项目覆盖**,也不会被 import。

---

## 2. 决策一览

| 编号 | 决策 | 简写 |
|---|---|---|
| D-1 | 三进程拆分:ASR daemon + TTS daemon + Orchestrator | 方案 2 |
| D-2 | 「人在场」信号:用户显式热键切换 | 信号 S1 |
| D-3 | TTS 引擎:Windows SAPI(纯本地,零外发) | 本地 SAPI |
| D-4 | 防回声:OI 说话期间,ASR daemon 自动 pause 麦克风 | daemon 静音 |
| D-5 | OI ↔ Daemon 接口:REST + HTTP(JSON) | REST |
| D-6 | ASR 后端:优先复用闪电说 `SenseVoice Small onnx`,失败则备选 | SenseVoice 优先 |
| D-7 | 仅 Windows;Linux/macOS 不在 POC 范围 | Windows-only |

---

## 3. 决策详情

### D-1:三进程拆分(ASR / TTS / Orchestrator)

#### 选择

```
+---------------------------+       +---------------------------+
|  voice-asr-daemon.py      |       |  voice-tts-daemon.py      |
|  - 持麦克风 (exclusive)   |       |  - 持扬声器 (exclusive)   |
|  - 全局热键监听           |       |  - 排队/中断              |
|  - VAD (silero-vad)       |       |  - TTS 引擎 (SAPI)        |
|  - SenseVoice Small 推理  |       |                           |
|  - 文本注入当前焦点       |       |                           |
|  - HTTP: localhost:8731   |       |  HTTP: localhost:8732     |
+-------------+-------------+       +-------------+-------------+
              |                                   |
              |         +---------------+         |
              +-------->| voice-       |<--------+
                        | orchestrator |
                        |              |
                        | - presence   |
                        | - routing    |
                        | - mute gate  |
                        |              |
                        | HTTP: 8730   |
                        +------+-------+
                               |
                               | REST
                               v
                    +----------+----------+
                    |  OI agent process   |
                    |  (按需启动)         |
                    +---------------------+
```

#### 为什么不选方案 1(单 daemon)

- 单 daemon 把 ASR / TTS / 编排全混在一起,**OI 调「让我说一句」**会和 ASR 路径冲突。
- 「人在场」判定需要看 OI 状态,单 daemon 看不到自己之外的 OI,被强行嵌入。

#### 为什么不选方案 3(双 daemon + 时序启发式)

- 「OI 说话判定」靠「最近是否按过热键」**误判太多**。
- 「OI 主动问你」(你没按热键)的死循环无解。

#### Orchestrator 的「在场感知」信号源

- **唯一信号源:用户热键 `Ctrl+Shift+P` 切换 `presence_mode`**。
  - `voice`:OI 回复走 TTS daemon(扬声器播报)
  - `text`:OI 回复走 IM 客户端(钉钉/微信/飞书等,**具体客户端实现 §3.2 暂留**)
  - `auto`(默认):**等价于 `voice`,但显式提示用户「OI 现在不知道你在不在,请按 Ctrl+Shift+P 切换」**(避免静默默认)

**触发再讨论**的条件:

- 你发现 90% 时间都忘记切 `presence_mode`,需要更高自动化 → 引入信号 S2(IM 状态)。
- 你发现需要让 OI 自己感知「人脸在不在」,需要更准的信号 → 引入信号 S3(摄像头)——但**这跟「隐私从基础做起」相反,必须 explicit consent**。

### D-2:人在场信号 — 用户显式热键切换(信号 S1)

#### 选择

- 全局热键 `Ctrl+Shift+P` 在 **orchestrator** 上注册(避免和 ASR daemon 热键冲突)。
- 按一下 = 切换 `presence_mode`(`voice` ↔ `text` ↔ `auto` 循环)。
- Orchestrator 启动时显示一个 **10px 高的状态条**(always-on-top,可隐藏):显示当前 mode,避免用户忘了自己切到哪。

#### 为什么不是 S2(IM 状态)

- S2 需要 hook IM 客户端(微信/钉钉/飞书),**每个客户端协议不同,要写 N 个适配器**。
- 误判率高:IM 在推消息不代表你不在场(可能在后台挂着)。

#### 为什么不是 S3(生理信号)

- **摄像头持续采集 + 人脸检测**,跟「音频不上云」的隐私承诺直接矛盾。
- POC 阶段**禁止**引入 S3。

#### 自动模式(`auto`)的语义

**`auto` 实际上等于 `voice` + 一个 UI 提示「OI 不知道你在不在」**——**不做任何自动判断**。**默认 mode 是 `voice`**(假设人正场),但用户首次启动会被提示「按 Ctrl+Shift+P 可切换 mode」。

**理由**:**自动判定没有零误判方案**——POC 阶段不假装能自动判断,**用户显式切**最稳。

### D-3:TTS 引擎 — Windows SAPI(纯本地)

#### 选择

- 使用 `win32com.client.Dispatch("SAPI.SpVoice")`(Python `pywin32` 绑定)或 `.NET System.Speech.Synthesis`。
- 纯本地,**零网络请求**。

#### 为什么不是云 TTS

- 你已经明确「隐私从基础做起」,**TTS 上传文本到云端 = 违背**。
- 云 TTS 的好处(好听)是 **nice-to-have 不是 must-have**。

#### 为什么不是本地神经网络 TTS(VITS / CosyVoice / MiniMax)

- 体积大(>500MB),冷启动慢。
- 声音质量提升有限(POC 阶段不必要)。
- SAPI 声音「生硬但能听」对自用 POC 够用。

**触发再讨论**的条件:

- 你发现 SAPI 声音「听不清 / 听不出是谁说话」,**影响 OI 协作效率**。
- 你本地有可用 GPU + 已经下载好 VITS/CosyVoice 模型。

### D-4:防回声 — OI 说话期间 ASR daemon 自动 pause 麦克风

#### 选择

- TTS daemon 在播放前,发送 `MUTE_MIC` 信号到 ASR daemon(走 orchestrator 中转)。
- ASR daemon 收到信号后 **pause 麦克风采集 + 缓存待处理 chunk**(短暂)。
- TTS daemon 播放完毕,发送 `UNMUTE_MIC` 信号,ASR daemon 恢复。

#### 信号时序

```
OI: "告诉用户结果"
  -> Orchestrator: presence_mode=voice? yes
     -> TTS daemon: TTS_MIC_MUTE
        -> ASR daemon: 暂停
     -> TTS daemon: 播放
     -> TTS daemon: TTS_MIC_UNMUTE
        -> ASR daemon: 恢复
  -> Orchestrator: presence_mode=text? yes (替代路径)
     -> IM 客户端: 发送文本(具体客户端 §3.2 暂留)
```

#### 为什么不需要声学回声消除(AEC)

- AEC 需要采扬声器输出做减法,**实现复杂、要 reference signal**。
- 「mute mic」= 直接不录,**0% 误识别但代价是 OI 说话期间你说话会被丢弃**(几秒)。
- 自用场景 OI 说话一般 5-15 秒,**这个 trade-off 完全可接受**。

### D-5:OI ↔ Daemon 接口 — REST + HTTP(JSON)

#### 选择

- Orchestrator 在 `http://127.0.0.1:8730` 暴露 REST。
- 所有 daemon 在 `127.0.0.1` 监听,**只 bind 到 loopback**。
- 鉴权:首次启动生成 `~/.voice_input/auth_token`,OI 进程启动时读这个 token,作为 `Authorization: Bearer <token>` header。
- **所有 daemon 进程拒绝非 loopback 请求**(防火墙层面 + 代码层面双重保护)。

#### API 设计(初版)

| Method | Path | 用途 |
|---|---|---|
| `GET` | `/health` | 健康检查,返回各 daemon 状态 |
| `GET` | `/presence` | 当前 `presence_mode` |
| `POST` | `/presence` | 切换 `presence_mode` |
| `POST` | `/transcribe` | 上传一段音频,返回识别文本(用于 OI 跑批量 ASR) |
| `POST` | `/speak` | OI 提交一段文本 → orchestrator 路由 → TTS 或 IM |
| `POST` | `/mute` | TTS daemon 触发,通知 ASR daemon 静音 |
| `POST` | `/unmute` | 同上,恢复 |
| `WS` | `/ws` | 实时识别流(可选,POC 阶段不实现) |

#### 为什么不是 STDIO + JSON-RPC

- STDIO 耦合 OI 进程生命周期,**OI 退出所有 daemon 都退出**。
- OI 是按需调用的子进程,**daemon 应该独立长驻**,OI 跑/不跑都能用 ASR。
- REST 让 OI 用 `requests` / `urllib` 调,**不依赖 OI 内部 Python 版本**。

### D-6:ASR 后端 — SenseVoice Small 优先,失败则备选

#### 选择

- **首选模型**:SenseVoice Small (onnx),路径 `%AppData%\Shandianshuo\models\sensevoice-small\`(复用闪电说现成模型)。
- **加载失败则备选**(依次尝试):
  1. 用户自配路径(`~/.voice_input/asr_model/` 下的 onnx)
  2. 自动从 **ModelScope 镜像**下载 SenseVoice Small(锁定 SHA256,避免被替换)
  3. 备选模型:Paraformer-small(onnx)、FunASR-nano(onnx)
- **下载源锁**:仅 `https://www.modelscope.cn/` 和 `https://hf-mirror.com/`,**禁止 git clone / curl 任意 URL**。
- **下载校验**:SHA256 比对模型文件 + 签名文件,**校验失败 → 拒绝加载**。

#### 为什么是 SenseVoice

- 你已经下载好,**减少 1GB+ 下载流量**。
- 中英文混合支持好,**闪电说验证过**。
- onnx 推理 CPU 跑 ~0.3x 实时,**自用 CPU 完全够用**。

#### 为什么不是 Whisper

- Whisper large-v3 onnx ~3GB,大。
- Whisper.cpp 在 Windows 上**C++ 编译链容易出岔**,onnxruntime + Python 更稳。

#### 为什么不直接调闪电说进程

- 闪电说有自己的 UI / 鉴权,**耦合太深**。
- 闪电说也有云端兜底,**触发「云端无意调用」风险**。
- **完全独立 = 隐私承诺可证**。

### D-7:仅 Windows

#### 选择

- 路径、API、注入方式全部按 Windows 设计。
- Linux/macOS 路径**留 hook 但不实现**。

#### 为什么

- 自用 + 「OI 在 Windows」 + 「闪电说在 Windows」——**目标平台单一**。
- 跨平台 IME/音频/注入**复杂度翻 3 倍**,POC 阶段不值。

---

## 4. 仓库布局(初版)

```
C:/Users/Administrator/voice_input/
├── docs/
│   ├── adr/
│   │   └── ADR-001-local-voice-input-architecture.md   ← 本文档
│   ├── privacy.md                                       ← 隐私边界声明
│   └── threat-model.md                                  ← 威胁模型
├── src/voice_input/
│   ├── __init__.py
│   ├── config.py                                        ← 路径/端口/模型路径
│   ├── auth.py                                          ← auth_token 生成与校验
│   ├── asr_daemon.py                                    ← ASR daemon (port 8731)
│   ├── tts_daemon.py                                    ← TTS daemon (port 8732)
│   ├── orchestrator.py                                  ← 编排 (port 8730)
│   ├── asr/
│   │   ├── __init__.py
│   │   ├── sensevoice.py                                ← SenseVoice 推理
│   │   └── vad.py                                       ← silero-vad
│   ├── tts/
│   │   ├── __init__.py
│   │   └── sapi.py                                      ← Windows SAPI 绑定
│   ├── audio/
│   │   ├── __init__.py
│   │   ├── capture.py                                   ← sounddevice 麦克风
│   │   └── inject.py                                    ← 文本注入(剪贴板 + 粘贴)
│   ├── hotkey/
│   │   ├── __init__.py
│   │   └── keyboard_global.py                           ← 全局热键
│   └── routes.py                                        ← FastAPI 路由聚合
├── clients/
│   └── oi_client.py                                     ← OI 侧便捷调用接口
├── tests/
│   ├── test_asr_daemon.py
│   ├── test_tts_daemon.py
│   ├── test_orchestrator.py
│   └── test_e2e_no_network.py                           ← 断网 e2e 验证
├── scripts/
│   ├── install_sensevoice.py                            ← 模型下载/校验
│   ├── gen_auth_token.py
│   └── verify_offline.py                                ← 验证零外发请求
├── pyproject.toml
├── README.md
└── .gitignore
```

**预估行数**:1500-2500 行 Python,1 个文件 ~80-150 行。
**预估工作量**:3-5 天(自用场景)。

---

## 5. 隐私边界声明(用户视角)

> 详见 [privacy.md](../privacy.md) 完整版。

### 5.1 不上云的部分

- **音频字节流**(麦克风 → ASR):**永远不上云**。SenseVoice Small 在本地推理。
- **TTS 调用**:Windows SAPI 本地,**永远不上云**。
- **全局热键状态 / 麦克风静音状态 / 文本注入操作**:**永远不上云**。

### 5.2 可能上云的部分

- **ASR 输出的文本**:**可能上云**——因为 OI agent 拿到这个文本后,会送给云端 LLM(Qwen / DeepSeek / GPT 等)。
- **OI 提交给 TTS 的文本**:**可能上云**——POC 阶段 TTS 走 SAPI 不上云,但**未来可能替换为云 TTS**,届时文本会发给云 TTS 厂商。

### 5.3 用户可控的开关

- 用户**完全控制** OI 用什么 LLM。OI 配本地 Ollama = 全链路本地。
- 用户**完全控制** TTS 引擎(SAPI / 云 / 本地神经网络)。POC 锁 SAPI,锁了就不动。

### 5.4 可证 / 可审计

- 项目根目录 `scripts/verify_offline.py`:**自动启动各 daemon,跑一个完整 e2e 流程,Wireshark/firewall log 验证零外发请求**(除显式声明的 LLM endpoint)。
- 日志 `~/.voice_input/logs/`:**每个 daemon 的网络请求全部记录**(包括尝试 bind 到非 loopback 的失败请求)。

---

## 6. 触发再讨论的条件

| 触发 | 重新讨论的事项 |
|---|---|
| SAPI 声音听不清 / 影响 OI 协作效率 | 升级到本地神经网络 TTS(§3.3) |
| 90% 时间忘记切 `presence_mode` | 引入信号 S2(IM 状态)或简化的「按 ASR 热键后 30 秒内 = 视为在场」启发式 |
| OI 想让本地所有进程都「听见」当前文本 | 扩 `audio/inject.py` 支持窗口句柄指定注入 |
| OI 想跑「持续录音流」 | 引入 WebSocket `/ws` 接口,加 streaming VAD |
| 你想上 macOS / Linux | 跨平台路径展开,扩 audio/inject 抽象层 |
| 你想接云 TTS | 扩 tts 模块加 cloud provider + 隐私协议重写 |
| 你想拿这套工具给别人用(非自用) | 重写 UX + 加安装包/签名,本 ADR 大部分决策会改 |

---

## 7. 旧 daemon 处理

`C:/Users/Administrator/voice_agent/daemon.py`(935 行,STEPFUN 云端全栈):

- **不删除**,作为「为什么不要把云端优先的 daemon 直接演进成本地化」的历史证据。
- **归档**:在 README 顶部加注「本项目已被 voice_input/ 替代,新项目不再演进此 daemon」。
- **不 import**——新项目代码完全不引用 voice_agent/。

---

## 8. 待用户确认事项(POC 开工前)

1. [ ] **仓库路径**:`C:/Users/Administrator/voice_input/`(本 ADR 假设)。
2. [ ] **「自动 mode」语义**:`auto == voice + UI 提示` 可接受吗?
3. [ ] **`OI 想说一句」的入口**:OI 调 `POST /speak {text: "..."}` 由 orchestrator 路由,可以吗?还是希望 OI 直接调 TTS daemon 绕开 orchestrator?
4. [ ] **TTS 失败 fallback**:TTS daemon 不可用时,orchestrator 默认把 OI 的话发到「系统通知」(Windows toast)?还是 fallback 到 SAPI 再试一次?
5. [ ] **`presence_mode=auto` 是否要彻底删除**?(我倾向保留作为「UI 提示」通道,但简化语义)。

**全部确认后开始 v0.1 骨架搭建**。