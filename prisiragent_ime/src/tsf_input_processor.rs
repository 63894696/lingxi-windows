//! ITfTextInputProcessor + ITfSource + ITfKeyEventSink + ITfThreadMgrEventSink
//! 四接口合一 COM 对象 —— v0.8 真 TSF 输入路径接通。
//!
//! 设计要点(关键约束):
//!   1. 同一 COM 对象同时实现 4 个接口 → TSF 在 Activate 时 QueryInterface(IID_ITfKeyEventSink)
//!      必须拿到 self。`#[windows::core::implement(...)]` 宏生成的多接口 vtable 天然支持。
//!   2. Activate(ITfThreadMgr, tid):
//!      - 保存 ptim 到 self.tim
//!      - 调 `ptim.GetFocus()` 取 ITfDocumentMgr → `ITfContext`
//!      - 调 `ITfSource::AdviseSink(IID_ITfKeyEventSink, self)` 拿 cookie
//!      - 调 `ITfSource::AdviseSink(IID_ITfThreadMgrEventSink, self)` 监听聚焦切换
//!      - 调 `prisir_ime.dll` LoadLibrary + LoadEngine 准备引擎句柄
//!   3. OnKeyDown(WPARAM, LPARAM) → ITfKeyEventSink:
//!      - 解析 VK → 调 PinyinBuffer 状态机(on_char / on_digit / on_space / on_escape / on_backspace)
//!      - 中文模式:把当前 buffer 写到 ITfContext::StartComposition 的 range 上(composing 显示)
//!      - 英文模式(Shift 按下 / 用户切换):commit 字母直接 passthrough
//!      - 缓冲区有变化 → 调 ITfInsertAtSelection::InsertTextAtSelection 上屏 + EndComposition
//!   4. OnKeyUp:清 shift_held(用于 Shift 临时切英文)
//!   5. ITfContext 通过保存的 self.context 句柄,每次 OnThreadMgrEvent::OnSetFocus
//!      重新拉一次 — 否则切换窗口时 context 失效,候选上屏会失败。
//!
//! 注:InsertTextAtSelection 走 ITfInsertAtSelection 接口(ITfContext 同时实现),
//! 返回 ITfRange 表示插入位置。这里先不做候选 UI(UI 渲染放 v0.9),v0.8 只打通
//! "按键 → 状态机 → 上屏文字" 主链路。
#![allow(non_snake_case, non_upper_case_globals)]

use std::sync::{Arc, Mutex, OnceLock};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::UI::TextServices::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState, VK_SHIFT};

// ──────────────────────────────────────────────────────────────────────
// 常量

/// 实时查询 Shift 是否按住(2026-09-01 修「大写卡死」):
/// 之前用 shift_held 跟踪状态(OnKeyDown 置 true / OnKeyUp 置 false),但 OnKeyUp
/// 会丢(焦点切换/事件路由到别的进程)→ shift_held 卡死 true → 中英两模式全大写+拼音不进。
/// 改成每次按键实时查询物理键态,根除跟踪状态卡死这一类问题。
/// 返 true = Shift 当前按下。
/// 2026-09-09(#104 五轮 Shift+- 出 _ 根因):改用 GetAsyncKeyState 而非 GetKeyState。
/// GetKeyState 是**同步队列态**,在 TSF 的 OnKeyDown/OnTestKeyDown sink 回调里按键消息
/// 尚未进当前线程输入队列,对刚按下的 Shift 可能返回旧值(未按下)→ shift 被误判 false →
/// 0xBD 走 unshift 分支出半角 - / 键被放行由系统画原生 _。真实键盘按住较久时碰巧读到按下
/// (本机正常),注入/快速击键则读不到(VM 出 _),解释了「本机好 / VM 坏」。GetAsyncKeyState
/// 直接读驱动级物理态,与消息队列无关,是微软对 TIP 读修饰键的官方建议。
fn shift_is_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 }
}

/// Ctrl 当前是否按下。
/// 2026-09-02 修「Ctrl 组合键失效」:wants_key_state 对 A-Z 无条件吃,Ctrl+C/V/Z 被吞。
/// 2026-12-10 修「语音上屏出 v/中」:语音程序用 pyautogui.hotkey('ctrl','v') 注入粘贴键,
/// 诊断日志实测同一毫秒到达 TSF 时 GetAsyncKeyState(VK_CONTROL) 仍为 false(注入键的
/// 异步全局态传播有延迟),V 被当字母吞进拼音候选栏。改为**两个 API 并集**:
/// - GetAsyncKeyState: 真实物理键,驱动级态,保持原有行为不变(不影响日常 Ctrl+C/V/A)
/// - GetKeyState: 线程消息队列态,Ctrl 按下消息先于 V 被队列处理,合成键也能读到
/// 只改 Ctrl(不动 shift_is_down —— #104 的 VM Shift+- 老 bug 是它从 GetKeyState 换成
/// GetAsyncKeyState 修的,不能回退)。VK_CONTROL=0x11 是左右 Ctrl 的归并码。
fn ctrl_is_down() -> bool {
    unsafe {
        ((GetAsyncKeyState(0x11) as u16 & 0x8000) != 0)
            || ((GetKeyState(0x11) as u16 & 0x8000) != 0)
    }
}

/// Alt 当前是否按下(VK_MENU=0x12,实时物理态)。Alt+字母 = 菜单/快捷键,必须放行。
fn alt_is_down() -> bool {
    unsafe { (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0 }
}

/// Win 当前是否按下(左右 Win 任一)。
fn win_is_down() -> bool {
    unsafe {
        let l = (GetAsyncKeyState(0x5B) as u16 & 0x8000) != 0;
        let r = (GetAsyncKeyState(0x5C) as u16 & 0x8000) != 0;
        l || r
    }
}

/// 快捷造词热键(默认 Ctrl+Alt+E,2026-11-24 借鉴影子输入法)。
///
/// **2026-11-25 改为可配**:测试机上 Ctrl+Alt+E 被别的软件抢走,输入法根本收不到。
/// 组合/开关读 `%LOCALAPPDATA%\Prisir\IME\quick_add_hotkey.json`
/// (见 `hotkey::QuickAddHotkey`),`--quick-add-hotkey` 与托盘菜单可改;
/// 配成 off 时这里恒 false,功能只从菜单「造词」进。
///
/// **判定只写这一份**:OnTestKeyDown「吃不吃」与 OnKeyDown「实际怎么处理」必须完全一致,
/// 两侧不一致就会让 TSF 收到矛盾信号丢键(2026-09-01 实测:整键全无效)。
fn is_quick_add_hotkey(vk: u16) -> bool {
    crate::hotkey::load_quick_add().matches(
        vk, ctrl_is_down(), alt_is_down(), shift_is_down(), win_is_down(),
    )
}
// ──────────────────────────────────────────────────────────────────────

/// Prisir IME 的 CLSID(与 register.rs:CLSID_PRISIR_IME_STR + com_class_factory.rs 一致)。
pub const CLSID_PRISIR_IME: GUID = GUID::from_u128(0xA1B2_C3D4_E5F6_7890_ABCD_EF1234567890);

/// 翻页方向(2026-12-06)。
///
/// 打字中只有 `-`(0xBD) 上一页 / `=`(0xBB) 下一页 两个翻页键 —— 对齐微软拼音/搜狗拼音。
/// 详见 `TsfInputProcessor::paging_dir` 的注释(那里记了 `,` `.` 被误当翻页键的整段历史)。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PageDir {
    /// 下一页(`=`)
    Next,
    /// 上一页(`-`)
    Prev,
}

/// 打字中按 OEM 标点键的处置(2026-12-06)。详见 `TsfInputProcessor::punct_action`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PunctAction {
    /// 翻页(打字中且没按 Shift):`=` 下一页 / `-` 上一页。
    Page(PageDir),
    /// 先上屏当前候选,再上屏标点(打字中)——「你好，」顺序正确。
    CommitThenPunct,
    /// 只上屏标点(不在打字,或按了 Shift 走上档)。
    PunctOnly,
}

// ── TSF 接口 IID (windows-rs 0.58 不导出这些 IID 常量,直接照 SDK 写) ──
//
// 来自 msctf.h。`#[implement(...)]` 宏生成的 vtable 内部已经用了同一组 IID,
// 客户端 AdviseSink 传过来的 IID 必须匹配。

/// `IID_ITfKeyEventSink` = {aa80e7f5-2021-11d2-93e0-0060b067b86e}
pub const IID_ITF_KEY_EVENT_SINK: GUID = GUID::from_u128(0xaa80e7f5_2021_11d2_93e0_0060b067b86e);

/// `IID_ITfThreadMgrEventSink` = {aa80e80e-2021-11d2-93e0-0060b067b86e}
pub const IID_ITF_THREAD_MGR_EVENT_SINK: GUID = GUID::from_u128(0xaa80e80e_2021_11d2_93e0_0060b067b86e);

/// LangBarItem GUID(进程内任意唯一 GUID) — windows crate 已从 msctf.h 拿:
/// IID_ITfLangBarItemSink = {57dbe1a0-de25-11d2-afdd-00105a2799b5}。
/// 但我们注册自己的 LangBarItem 用的是 guidItem,不是 IID。这里随机一个唯一 GUID。
pub const GUID_PRISIR_LANGBAR_ITEM: GUID =
    GUID::from_u128(0x12345678_1234_1234_1234_123456789001);

// ──────────────────────────────────────────────────────────────────────
// 公开 TsfInputProcessor COM 类 — 5 接口合一
// ──────────────────────────────────────────────────────────────────────

/// 6 接口 COM 对象:`ITfTextInputProcessor` + `ITfTextInputProcessorEx` + `ITfSource` + `ITfKeyEventSink` +
/// `ITfThreadMgrEventSink` + `ITfLangBarItemSink` + `ITfCompositionSink`。
/// `windows::core::implement!` 宏为这 7 个接口生成 vtable,以及 `AddRef / Release / QueryInterface`。
///
/// **T25 修复**:必须显式加上 `ITfTextInputProcessorEx`。explorer 启动走
/// ImmSetActiveContext → msctf!CtfImeAssociateFocus → TF_SendLangBandMsg 时,msctf 会
/// QueryInterface 出 ITfTextInputProcessorEx 并调它的 ActivateEx。如果我们没 implement 这个接口,
/// implement 宏会给「required 但 _Impl 没写」的方法生成一个 zero-out-params 默认 stub,
/// 该 stub 盲写调用方传入的 out-ptr(本次 r8=0x38 垃圾地址)→ c0000005 把 explorer 干崩。
/// 显式实现 ActivateEx(内部转调同一 activate_inner)后,这个 slot 被真方法占据,不再踩 stub。
#[windows::core::implement(
    ITfTextInputProcessor,
    ITfTextInputProcessorEx,
    ITfSource,
    ITfKeyEventSink,
    ITfThreadMgrEventSink,
    ITfLangBarItemSink,
    ITfCompositionSink,
    ITfTextEditSink
)]
pub struct TsfInputProcessor {
    /// 引用计数(由宏自动维护)。
    #[allow(dead_code)]
    pub(crate) ref_count: u32,
    /// `Activate()` 保存的 ITfThreadMgr 句柄 — TSF 主动通过它枚举文档。
    /// `Arc<Mutex<Option<ITfThreadMgr>>>` 因为我们需要跨越 `&self` 边界访问。
    pub(crate) tim: Arc<Mutex<Option<ITfThreadMgr>>>,
    /// Activate 传入的 client id(tid)— AdviseKeyEventSink/UnadviseKeyEventSink 都要用。
    pub(crate) client_tid: Arc<Mutex<u32>>,
    /// 当前聚焦的 ITfContext — OnKeyDown / OnThreadMgrEvent 都会用到。
    pub(crate) context: Arc<Mutex<Option<ITfContext>>>,
    /// ITfContext 上 AdviseSink(IID_ITfKeyEventSink) 拿到的 cookie。Deactivate 时用。
    pub(crate) key_sink_cookie: Arc<Mutex<u32>>,
    /// ITfThreadMgr 上 AdviseSink(IID_ITfThreadMgrEventSink) 拿到的 cookie。
    pub(crate) threadmgr_sink_cookie: Arc<Mutex<u32>>,
    /// ITfTextEditSink 挂在哪个 context 上(2026-12-05:外部编辑/光标移动检测)。
    /// 换 context 必须先撤旧再挂新,故这里留存句柄与 cookie。
    pub(crate) edit_sink_ctx: Arc<Mutex<Option<ITfContext>>>,
    /// ITfTextEditSink 的 AdviseSink cookie。
    pub(crate) edit_sink_cookie: Arc<Mutex<u32>>,
    /// 拼音缓冲区 + FFI 引擎句柄。状态机在这里吃按键、做候选。
    pub(crate) state: Arc<Mutex<ProcessorState>>,
    // ── T20 新增字段 ──
    /// 当前模式 — true = 中文(composing), false = 英文(passthrough)。
    /// 用户决策:默认中文。Shift 按下时临时英文,松开恢复中文。
    pub(crate) is_chinese_mode: Arc<Mutex<bool>>,
    /// Shift 按下状态 — true 表示当前临时英文模式。
    pub(crate) shift_held: Arc<Mutex<bool>>,
    /// Composition 句柄 — StartComposition() 返的 ITfComposition。
    pub(crate) composition: Arc<Mutex<Option<ITfComposition>>>,
    /// Composition range — 在 ITfContext 上 SetText 用。
    pub(crate) composition_range: Arc<Mutex<Option<ITfRange>>>,
    /// LangBarItem 实例 — LangBar 按钮,用于点中/英图标切换。
    pub(crate) langbar_item: Arc<Mutex<Option<ITfLangBarItem>>>,
    /// LangBarItemMgr — 用于 AddItem / RemoveItem。
    pub(crate) langbar_mgr: Arc<Mutex<Option<ITfLangBarItemMgr>>>,
    /// LangBar AdviseItemSink cookie。
    pub(crate) langbar_cookie: Arc<Mutex<u32>>,
    /// LangBar OnClick 翻转模式后置 true,OnKeyDown 入口检查到会 EndComposition。
    /// 必须跟 langbar.rs::PrisirLangBarItem 共享同一个 Arc。
    pub(crate) pending_mode_change: Arc<Mutex<bool>>,
    /// 中/英标点模式 — true = 中文标点(,。;「」), false = 英文标点(,.;"")。
    /// 状态条「标」按钮翻转;OnKeyDown 按它决定标点映射。默认中文标点。
    pub(crate) is_chinese_punct: Arc<Mutex<bool>>,
    /// 中文双引号开/闭交替标志 — true = 下一次出开引号 "(0x201C), false = 出闭引号 "(0x201D)。
    /// 微软拼音中文模式按 Shift+' 时 "" 成对交替;单次 map_punct 无状态,故在 OnKeyDown 记录。
    /// 2026-09-09(#103 四轮):对齐微软,不再每次都出开引号 ""。
    pub(crate) quote_open_next: Arc<Mutex<bool>>,
}

impl TsfInputProcessor {
    pub fn new() -> Self {
        Self {
            ref_count: 1,
            tim: Arc::new(Mutex::new(None)),
            client_tid: Arc::new(Mutex::new(0)),
            context: Arc::new(Mutex::new(None)),
            key_sink_cookie: Arc::new(Mutex::new(0)),
            threadmgr_sink_cookie: Arc::new(Mutex::new(0)),
            edit_sink_ctx: Arc::new(Mutex::new(None)),
            edit_sink_cookie: Arc::new(Mutex::new(0)),
            state: Arc::new(Mutex::new(ProcessorState::new())),
            // T20 初始化:默认中文模式,Shift 未按,无 composition,无 langbar。
            is_chinese_mode: Arc::new(Mutex::new(true)),
            shift_held: Arc::new(Mutex::new(false)),
            composition: Arc::new(Mutex::new(None)),
            composition_range: Arc::new(Mutex::new(None)),
            langbar_item: Arc::new(Mutex::new(None)),
            langbar_mgr: Arc::new(Mutex::new(None)),
            langbar_cookie: Arc::new(Mutex::new(0)),
            pending_mode_change: Arc::new(Mutex::new(false)),
            is_chinese_punct: Arc::new(Mutex::new(true)),
            quote_open_next: Arc::new(Mutex::new(true)),
        }
    }
}

impl Default for TsfInputProcessor {
    fn default() -> Self {
        Self::new()
    }
}

// ──────────────────────────────────────────────────────────────────────
// 状态机包装 — 把 keystroke::PinyinBuffer + engine handle 放一起
// ──────────────────────────────────────────────────────────────────────

/// 特殊键处理结果(handle_special 返回)。
pub(crate) enum SpecialResult {
    /// 有候选上屏(空格/数字选中)。
    Commit(String),
    /// buffer 变了(退格删字母 / Esc 清空),需重刷 composition 或结束。
    Handled,
    /// 翻页(PgDn/PgUp/+-/,.):候选页变了,buffer 不变,只重刷候选窗。
    Repage,
    /// buffer 为空 — 此键与拼音无关,**放行**给 app(退格删文档 / 空格上屏空格 / Esc 给 app)。
    /// 2026-09-01 根因:buffer 空时仍吃退格 → 文档文字永远删不到(实测按键完全无效)。
    Passthrough,
}

/// 进程内单实例的 IME 状态。
pub(crate) struct ProcessorState {
    /// 拼音缓冲区(来自 keystroke.rs,纯 Rust 状态机)。
    pub pinyin: crate::keystroke::PinyinBuffer,
}

// ──────────────────────────────────────────────────────────────────────
// 引擎句柄进程级全局 — 2026-09-02 修「首次切换卡记事本 2 秒 + 候选窗跳变」。
// 原设计:句柄挂 ProcessorState(每个 COM 对象一份),首次按键 get_or_init 同步
// `prisir_ime_load` → 反序列化 322MB .idx + finalize 排序,实测 2.03 秒,阻塞
// OnKeyDown 线程 → 记事本卡死;加载期 query 返空,候选窗显示空/半残快照,加载完
// 才跳对(用户见「只显示数字4没字,等会跳成另外3个字」)。
// 改:进程级 OnceLock + 后台线程预建。engine_handle() 非阻塞(get 拿到就用、拿不到
// 返 null 不卡 UI),后台线程建好后 set。全局 static 无 COM 对象悬垂风险。
// **绝不能 LoadLibrary 在 loader lock 下**(DllGetClassObject/CreateInstance),
// 只在 OnKeyDown / Activate / 后台线程调用。
// ──────────────────────────────────────────────────────────────────────
/// 引擎句柄包装:裸指针不 Send/Sync,显式声明以便装进 static OnceLock + 跨线程 set。
/// SAFETY: 句柄建成后只读共享;prisir_ime 引擎 query 走 &self 只读(内存索引 + SQLite
/// 连接),进程内多 STA 线程只读访问,与激活后逐键调用场景一致。建/写只发生一次(后台线程)。
#[derive(Clone, Copy)]
struct EnginePtr(*mut std::ffi::c_void);
unsafe impl Send for EnginePtr {}
unsafe impl Sync for EnginePtr {}

static ENGINE_HANDLE: OnceLock<EnginePtr> = OnceLock::new();
static ENGINE_BUILDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 非阻塞拿引擎句柄:已建好返句柄,没建好触发后台预建并返 null(候选暂空,不卡 UI)。
pub(crate) fn engine_handle_async() -> *mut std::ffi::c_void {
    if let Some(h) = ENGINE_HANDLE.get() {
        return h.0;
    }
    // CAS 保证只 spawn 一次后台建引擎。
    if !ENGINE_BUILDING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("engine_build: spawn background thread");
        std::thread::spawn(|| {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry("engine_build: thread START (loading engine...)");
            let h = crate::ffi::load_engine_with_default_db();
            // 应用持久化的简繁偏好(对齐安卓 LayoutPref;0=简/1=繁)
            let pref = crate::status_bar::script_pref();
            if pref != 0 && !h.is_null() {
                crate::ffi::set_script_mode(h, pref);
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "engine_build: apply script pref = {pref}"));
            }
            // 应用持久化的 R1 强度 / R2 三元开关(2026-12-05)。
            // 两者此前只在引擎 AtomicU8 可调、重启回默认——违反方案「关掉必须真关、
            // 不因升级回滚」。配置落 completion_prefs.json,后台建引擎时一次性恢复。
            // 默认值与引擎一致(弱/开/3/2),旧安装无配置文件时无需改动。
            if !h.is_null() {
                let prefs = crate::completion_prefs::load_config();
                crate::completion_prefs::apply_all(h, &prefs);
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "engine_build: apply completion prefs = rerank {} / phrase {} ({},{})",
                    prefs.rerank_strength, prefs.phrase_enabled,
                    prefs.phrase_max_candidates, prefs.phrase_max_iterations));
            }
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "engine_build: background load DONE, handle_null={}", h.is_null()));
            // 失败绝不能写进 OnceLock：一次加载失败（DLL 缺失/被占用）会把空句柄
            // 永久缓存到进程退出，此后字母全被吞、候选永远空。只在成功时 set，
            // 并释放 BUILDING 标志，让下一次按键重新尝试加载。
            if h.is_null() {
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(
                    "engine_build: load FAILED, keep retryable (no null cached)");
                ENGINE_BUILDING.store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            // static OnceLock 进程级,无悬垂;set 只生效一次。
            let _ = ENGINE_HANDLE.set(EnginePtr(h));
            ENGINE_BUILDING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
    // 注:每日活跃信号挂在 activate_inner(切输入法即触发),不在此(引擎预建要打字才到)。
    std::ptr::null_mut()
}

impl ProcessorState {
    fn new() -> Self {
        Self {
            pinyin: crate::keystroke::PinyinBuffer::new(),
        }
    }

    /// 拿引擎句柄(非阻塞)。转发到进程级全局 `engine_handle_async`。
    /// 没建好返 null(query 返空候选,不卡 UI),后台线程建好后后续调用即得句柄。
    pub(crate) fn engine_handle(&self) -> *mut std::ffi::c_void {
        engine_handle_async()
    }
}

// 安全:Process 内部各字段在 com-apartment 单线程上下文中使用,但因为 Arc<Mutex<>> 包裹,
unsafe impl Send for TsfInputProcessor {}
unsafe impl Sync for TsfInputProcessor {}

// ──────────────────────────────────────────────────────────────────────
// ITfTextInputProcessor 接口实现 — Activate / Deactivate
// ──────────────────────────────────────────────────────────────────────

impl ITfTextInputProcessor_Impl for TsfInputProcessor_Impl {
    /// TSF 调用以激活本 IME — 此处装 ITfKeyEventSink + 装 ITfThreadMgrEventSink + 拿当前 context + 注册 LangBarItem。
    /// **TIPC 验证期也会调 Activate**,此时可能没有真实 focus 上下文 → GetFocus() 返 null,
    /// 任何 `?` 都会让 Activate 返 Err → TIPC 把本 TIP 从 Assemblies 剔除。必须对每个步骤容错。
    fn Activate(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> Result<()> {
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("TsfInputProcessor::Activate:ENTER");
        let r = self.activate_inner(ptim, tid);
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(if r.is_ok() {
            "TsfInputProcessor::Activate:OK"
        } else {
            "TsfInputProcessor::Activate:FAIL"
        });
        r
    }

    /// TSF 调用以停用本 IME — 撤销所有 sink,释放 context 句柄,Remove LangBarItem。
    fn Deactivate(&self) -> Result<()> {
        let inner = &self.this;
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("Deactivate: ENTER (destroy status bar + release owner)");

        // R1(2026-12-05):切 IME / 卸载 → commit 自缓冲作废(语境跨应用不可信)。
        {
            let h = inner.state.lock().unwrap_or_else(|e| e.into_inner()).engine_handle();
            crate::ffi::tsf_invalidate_context(h, 3 /* AppSwitched */);
        }

        // 0a. 销毁候选悬浮窗(切换输入法/卸载时)。先销毁,避免残留悬浮窗。
        crate::candidate_window::destroy(&crate::candidate_window::global_state());
        // 0a2. 销毁悬浮中/英状态条。
        crate::status_bar::destroy(&crate::status_bar::global_bar_state());
        // 0a3. 销毁符号/emoji 面板(切换输入法/卸载时,避免残留)。
        crate::panels::destroy(&crate::panels::global_panel_state());

        // 0. T20: 撤销 LangBarItem + AdviseItemSink
        //     拿 mgr 的 clone(防止 Option take 后 lifetime 冲突),RemoveItem + UnadviseItemSink。
        let mgr_opt = inner.langbar_mgr.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(mgr) = mgr_opt {
            let cookie = *inner.langbar_cookie.lock().unwrap_or_else(|e| e.into_inner());
            if cookie != 0 {
                if let Err(e) = unsafe { mgr.UnadviseItemSink(cookie) } {
                    eprintln!("[prisir_tsf] UnadviseItemSink failed: {e}");
                }
                *inner.langbar_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 0;
            }
            let item_opt = inner.langbar_item.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(item) = item_opt {
                if let Err(e) = unsafe { mgr.RemoveItem(&item) } {
                    eprintln!("[prisir_tsf] RemoveItem failed: {e}");
                }
            }
        }
        inner.langbar_item.lock().unwrap_or_else(|e| e.into_inner()).take();
        inner.langbar_mgr.lock().unwrap_or_else(|e| e.into_inner()).take();

        // 1. 撤销 ITfKeyEventSink — 走 ITfKeystrokeMgr::UnadviseKeyEventSink(tid)(与 Advise 对齐)
        if *inner.key_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) != 0 {
            if let Some(tim) = inner.tim.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                if let Ok(kmgr) = tim.cast::<ITfKeystrokeMgr>() {
                    let _ = unsafe { kmgr.UnadviseKeyEventSink(tid) };
                }
            }
            *inner.key_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        }

        // 2. 撤销 ITfThreadMgr 上的 ITfThreadMgrEventSink
        if let Some(tim) = inner.tim.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let cookie = *inner.threadmgr_sink_cookie.lock().unwrap_or_else(|e| e.into_inner());
            if cookie != 0 {
                let tim_source: ITfSource = tim.cast()?;
                let _ = unsafe { tim_source.UnadviseSink(cookie) };
                *inner.threadmgr_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 0;
            }
        }

        // 2b. 撤销当前 context 上的 ITfTextEditSink(2026-12-05)
        self.unadvise_edit_sink();

        // 3. 清空句柄
        inner.context.lock().unwrap_or_else(|e| e.into_inner()).take();
        inner.tim.lock().unwrap_or_else(|e| e.into_inner()).take();

        // 4. 清空拼音缓冲(下一轮激活是干净的)
        inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();

        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// 共享激活逻辑 — Activate 与 ActivateEx 都走这里(T25:避免两接口行为分叉)
// ──────────────────────────────────────────────────────────────────────

impl TsfInputProcessor_Impl {
    /// 把 ITfTextEditSink 挂到当前 context(2026-12-05)。
    /// 同一个 context 只挂一次(本函数在每键热路径上被调用,必须廉价)。
    /// TSF 的 sink 是**per-context** 的,换输入框就要换挂载点 —— 旧的要撤掉,
    /// 否则旧 context 的回调会带旧文档的事件进来。
    fn sync_edit_sink(&self, ctx: &ITfContext) {
        let inner = &self.this;
        // 已挂在同一个 context 上 → 直接返回(避免每键 AddRef/AdviseSink)。
        // 注意:挂失败时也会记下 ctx(见下面 Err 分支),否则每个键都会重试一次失败的
        // AdviseSink,在热路径上白花开销。
        {
            let cur = inner.edit_sink_ctx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = cur.as_ref() {
                if windows::core::Interface::as_raw(old) == windows::core::Interface::as_raw(ctx) {
                    return;
                }
            }
        }
        self.unadvise_edit_sink();
        let Ok(src) = ctx.cast::<ITfSource>() else { return };
        let Ok(me) = (unsafe { self.cast::<IUnknown>() }) else { return };
        match unsafe { src.AdviseSink(&ITfTextEditSink::IID, &me) } {
            Ok(cookie) => {
                *inner.edit_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = cookie;
                *inner.edit_sink_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "TextEditSink: armed on ctx={:p} cookie={cookie}", ctx.as_raw()));
            }
            Err(_e) => {
                // 记下 ctx(即便失败)避免热路径反复重试;换 context 时会重挂。
                *inner.edit_sink_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
                *inner.edit_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 0;
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "TextEditSink: AdviseSink FAIL hr=0x{:08X}", _e.code().0 as u32));
            }
        }
    }

    /// 撤掉 ITfTextEditSink(失焦 / 换 context / Deactivate)。
    fn unadvise_edit_sink(&self) {
        let inner = &self.this;
        let ctx = inner.edit_sink_ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let cookie = *inner.edit_sink_cookie.lock().unwrap_or_else(|e| e.into_inner());
        *inner.edit_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        if let (Some(ctx), true) = (ctx, cookie != 0) {
            // 必须用**挂载时那个** context 的 ITfSource 去撤,否则拿不到同一个 sink 槽。
            if let Ok(src) = ctx.cast::<ITfSource>() {
                let _ = unsafe { src.UnadviseSink(cookie) };
            }
        }
    }

    /// 真正的激活实现。`Activate` 与 `ITfTextInputProcessorEx::ActivateEx` 都转调到这里。
    /// 每个步骤容错:TIPC 验证期可能无 focus 上下文,任何一步失败都不让整体返 Err。
    fn activate_inner(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> Result<()> {
        // T25+ 诊断宏:把激活链路每一步写进 dll log(ctfmon/系统进程里 eprintln 不可见)。
        #[cfg(feature = "dllentry_log")]
        macro_rules! alog {
            ($($arg:tt)*) => { crate::com_class_factory::log_dll_entry(&format!($($arg)*)) };
        }
        #[cfg(not(feature = "dllentry_log"))]
        macro_rules! alog { ($($arg:tt)*) => {{}} }

        let ptim = match ptim {
            Some(t) => t,
            None => {
                eprintln!("[prisir_tsf] Activate: ptim is null (validation?), succeed as no-op");
                alog!("activate_inner: ptim=NULL -> noop");
                return Ok(());
            }
        };
        let inner = &self.this;

        // 1. 保存 ITfThreadMgr 句柄(便于后续 GetFocus / SetFocus 调用)
        inner.tim.lock().unwrap_or_else(|e| e.into_inner()).replace(ptim.clone());

        // 1a0. 每日活跃信号(2026-09-04):切到 Prisir 输入法即算「活跃」,不管打不打字。
        //    挂 Activate 而非引擎预建(后者要真打字才触发;只翻菜单的用户统计不到)。
        //    tick 内部按本地日去重 + 异步后台 GET,不卡激活线程,失败静默。
        crate::active_signal::tick_daily_active();

        // 1a. 注册 ITfKeyEventSink — **不依赖 GetFocus,无条件最先武装**。
        //    2026-09-01 根因:Outlook/Win设置 等应用激活时 GetFocus 可能失败 → 旧代码走
        //    early-return,key sink 永不武装 → 打字出原字母(切搜狗再切回触发重新 Activate 才恢复)。
        //    AdviseKeyEventSink 只需 ptim+tid,与 focus context 无关,放最前保证总能武装。
        //    幂等:重复 Activate 先 Unadvise 再 Advise,避免重复订阅。
        {
            let tid_existing = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
            if *inner.key_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) != 0 && tid_existing != 0 {
                if let Ok(kmgr) = ptim.cast::<ITfKeystrokeMgr>() {
                    let _ = unsafe { kmgr.UnadviseKeyEventSink(tid_existing) };
                }
                *inner.key_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 0;
            }
            let ks_res: Result<()> = (|| {
                let kmgr: ITfKeystrokeMgr = ptim.cast()?;
                let me_sink: ITfKeyEventSink = unsafe { self.cast()? };
                unsafe { kmgr.AdviseKeyEventSink(tid, &me_sink, true) }
            })();
            match ks_res {
                Ok(()) => {
                    *inner.key_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = 1;
                    *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner()) = tid;
                    alog!("activate_inner: KeyEventSink armed via ITfKeystrokeMgr tid={tid}");
                }
                Err(e) => {
                    eprintln!("[prisir_tsf] AdviseKeyEventSink failed: {e}");
                    alog!("activate_inner: KeyEventSink AdviseKeyEventSink FAIL {e}");
                }
            }
        }

        // 1b. T20: 注册 LangBarItem (中/英切换按钮)。失败只打 warn,不影响 Activate 返 Ok。
        let langbar_item: Option<ITfLangBarItem> = (|| -> Option<ITfLangBarItem> {
            let mgr_res: Result<ITfLangBarItemMgr> = ptim.cast();
            let mgr = match mgr_res {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("[prisir_tsf] LangBarItemMgr cast failed: {e}");
                    alog!("activate_inner: LangBarItemMgr cast FAIL {e}");
                    return None;
                }
            };
            let mode_ref = inner.is_chinese_mode.clone();
            let pending_ref = inner.pending_mode_change.clone();
            let item: ITfLangBarItem =
                crate::langbar::PrisirLangBarItem::new(mode_ref, pending_ref).into();
            // 诊断(2026-09-01): mgr AddItem 需 QI 出 ITfLangBarItemButton 才能拿
            // OnClick/GetIcon/GetText。若我们的 implement 宏 QI 不到 Button → mgr 拿不到
            // 这些 → E_FAIL(可解释 GetIcon/GetText 从不被调)。先自测 QI。
            #[cfg(feature = "dllentry_log")]
            {
                let qi_btn: Result<ITfLangBarItemButton> = item.cast();
                crate::com_class_factory::log_dll_entry(&format!(
                    "activate_inner: item QI ITfLangBarItemButton = {}",
                    if qi_btn.is_ok() { "OK" } else { "FAIL" }
                ));
                let qi_src: Result<ITfSource> = item.cast();
                crate::com_class_factory::log_dll_entry(&format!(
                    "activate_inner: item QI ITfSource = {}",
                    if qi_src.is_ok() { "OK" } else { "FAIL" }
                ));
            }
            if let Err(e) = unsafe { mgr.AddItem(&item) } {
                eprintln!("[prisir_tsf] LangBarItemMgr::AddItem failed: {e}");
                alog!("activate_inner: LangBar AddItem FAIL {e}");
                return None;
            }
            let mut cookie: u32 = 0;
            let me_as_sink: ITfLangBarItemSink = unsafe { self.cast() }.ok()?;
            let guid_item = GUID_PRISIR_LANGBAR_ITEM;
            let adv_res = unsafe { mgr.AdviseItemSink(&me_as_sink, &mut cookie, &guid_item) };
            if let Err(e) = adv_res {
                eprintln!("[prisir_tsf] LangBarItemMgr::AdviseItemSink failed: {e}");
                alog!("activate_inner: LangBar AdviseItemSink FAIL {e}");
            }
            *inner.langbar_mgr.lock().unwrap_or_else(|e| e.into_inner()) = Some(mgr);
            *inner.langbar_cookie.lock().unwrap_or_else(|e| e.into_inner()) = cookie;
            *inner.langbar_item.lock().unwrap_or_else(|e| e.into_inner()) = Some(item.clone());
            eprintln!("[prisir_tsf] LangBarItem registered (cookie={cookie})");
            alog!("activate_inner: LangBar registered cookie={cookie}");
            Some(item)
        })();
        let _ = langbar_item;

        // 2. 拿当前聚焦的 ITfDocumentMgr / ITfContext — 失败走 no-op,下次 OnSetFocus 重装
        let dm = match unsafe { ptim.GetFocus() } {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[prisir_tsf] Activate: GetFocus() failed ({e}) — no focus ctx, skipping");
                alog!("activate_inner: GetFocus FAIL {e} -> EARLY RETURN (key sink NOT installed)");
                // 即便无 focus 也要先装 ThreadMgrEventSink,否则 OnSetFocus 永远不触发、无法补装 key sink。
                if let Ok(ts) = ptim.cast::<ITfSource>() {
                    if let Ok(mu) = unsafe { self.cast::<IUnknown>() } {
                        if let Ok(c) = unsafe { ts.AdviseSink(&IID_ITF_THREAD_MGR_EVENT_SINK, &mu) } {
                            *inner.threadmgr_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = c;
                            alog!("activate_inner: ThreadMgrEventSink armed early cookie={c} (will retry key sink on SetFocus)");
                        }
                    }
                }
                return Ok(());
            }
        };
        let ctx = match unsafe { dm.GetTop() } {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[prisir_tsf] Activate: GetTop() failed ({e}) — no top ctx, skipping");
                alog!("activate_inner: GetTop FAIL {e} -> no ctx (key sink NOT installed)");
                return Ok(());
            }
        };
        inner.context.lock().unwrap_or_else(|e| e.into_inner()).replace(ctx.clone());

        // 3a. 在当前 context 上装 ITfTextEditSink(2026-12-05):
        //     外部文档改动(粘贴/撤销/别的组件)与光标移动是 R1 语境失效的两个来源。
        //     sink 是 per-context 的,激活时挂一次,OnSetFocus 换框时重挂。
        self.sync_edit_sink(&ctx);

        // 3. KeyEventSink 已在 activate 开头(步骤 1a)无条件武装,此处不再重复。

        // 4. 在 ITfThreadMgr 上装 ITfThreadMgrEventSink — 监听窗口切换导致 context 变化
        let cookie_res2 = unsafe {
            let tim_source: ITfSource = ptim.cast()?;
            let me_as_unk2: IUnknown = self.cast()?;
            tim_source.AdviseSink(&IID_ITF_THREAD_MGR_EVENT_SINK, &me_as_unk2)
        };
        match cookie_res2 {
            Ok(c) => {
                *inner.threadmgr_sink_cookie.lock().unwrap_or_else(|e| e.into_inner()) = c;
                alog!("activate_inner: ThreadMgrEventSink armed cookie={c}");
            }
            Err(e) => {
                eprintln!("[prisir_tsf] AdviseSink(ITfThreadMgrEventSink) failed: {e}");
                alog!("activate_inner: ThreadMgrEventSink Advise FAIL {e}");
            }
        }

        // 5. 同步 conversion compartment(框架模式语义,非可视化)。
        //    19045 沉浸式指示器不据此为第三方 TIP 显示中/英(见 conversion_mode.rs 头);
        //    此处写入只为让应用/系统查 conversion mode 时读到对的值。
        {
            let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
            let chinese = *inner.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner());
            crate::conversion_mode::set_mode(ptim, tid, chinese);
        }

        // 6. 悬浮工具条(自绘,对齐搜狗/灵犀)— 19045 系统指示器不渲染第三方 TIP 中/英。
        //    按钮: 中/英 + 中/英标点 + 手写/符号/词库入口。仅 Prisir 激活时显示。
        //    bind_toggles 幂等(OnceLock);show 按当前 mode+punct 显示并置顶。
        {
            crate::status_bar::bind_toggles(
                inner.is_chinese_mode.clone(),
                inner.pending_mode_change.clone(),
                inner.is_chinese_punct.clone(),
            );
            let chinese = *inner.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner());
            let punct = *inner.is_chinese_punct.lock().unwrap_or_else(|e| e.into_inner());
            crate::status_bar::show(&crate::status_bar::global_bar_state(), chinese, punct, crate::status_bar::current_script_mode());
        }

        // 7. 符号/emoji 面板上屏通道(点选符号经此走 edit_session 上屏)。
        //    bind_commit 幂等(OnceLock),存 context/tid/composition 全局句柄。
        {
            crate::panels::bind_commit(
                inner.context.clone(),
                inner.client_tid.clone(),
                inner.composition.clone(),
                inner.composition_range.clone(),
            );
        }

        // 8. 切换输入法即后台预建引擎(2026-09-02):不等首次按键才建,用户切到 Prisir
        //    打字时引擎多半已就绪,首次按键就有候选,避免「首次切换卡 + 候选窗跳变」。
        //    engine_handle_async 非阻塞、幂等(CAS 只 spawn 一次),此处调用只触发预建。
        let _ = engine_handle_async();

        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfTextInputProcessorEx 接口实现 — ActivateEx(T25:显式实现,堵住 macro zero-out stub)
// ──────────────────────────────────────────────────────────────────────

impl ITfTextInputProcessorEx_Impl for TsfInputProcessor_Impl {
    /// TSF 在 Vista+ 优先调 ActivateEx(带 dwFlags)。内部转调同一 activate_inner,
    /// 否则 implement 宏会生成 zero-out stub 盲写调用方 out-ptr → explorer c0000005。
    fn ActivateEx(&self, ptim: Option<&ITfThreadMgr>, tid: u32, _dwflags: u32) -> Result<()> {
        eprintln!("[prisir_tsf] ActivateEx called (tid={tid}), delegating to activate_inner");
        // 版本指纹:确认 VM 跑的是否真为本次新编译(防 ctfmon/explorer 重启但旧 DLL 仍驻留
        // 未卸载 → 新逻辑不生效的部署假象,2026-09-09 #104 五轮排查 Shift+-)。
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!(
            "TsfInputProcessor::ActivateEx:ENTER build=paging_flat vkBDshift={} vkBDnoshift={}",
            TsfInputProcessor::wants_key_state_full(0xBD, true, true, false, false, true, true),
            TsfInputProcessor::wants_key_state_full(0xBD, true, true, false, false, true, false)
        ));
        let r = self.activate_inner(ptim, tid);
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(if r.is_ok() {
            "TsfInputProcessor::ActivateEx:OK"
        } else {
            "TsfInputProcessor::ActivateEx:FAIL"
        });
        r
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfSource 接口实现 — AdviseSink / UnadviseSink
// ──────────────────────────────────────────────────────────────────────

impl ITfSource_Impl for TsfInputProcessor_Impl {
    /// 客户端(ITfThreadMgr / ITfContext)注册事件 sink。
    /// TSF 标准做法: 客户端传 IID + IUnknown,sink 自己 cast。我们直接接收并保存即可。
    fn AdviseSink(&self, _riid: *const GUID, _punk: Option<&IUnknown>) -> Result<u32> {
        // v0.8 简化: 不区分 riid, 统一返非零 cookie 表示订阅成功。
        // 真正的区分在 windows-rs 0.58 内部 QueryInterface 阶段已经处理(它会从我们
        // 多接口 implement 中挑出匹配的 QueryInterface)。
        Ok(1)
    }

    fn UnadviseSink(&self, _dwcookie: u32) -> Result<()> {
        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfKeyEventSink 接口实现 — OnSetFocus / OnTestKeyDown / OnTestKeyUp /
//                          OnKeyDown / OnKeyUp / OnPreservedKey
// ──────────────────────────────────────────────────────────────────────

impl ITfKeyEventSink_Impl for TsfInputProcessor_Impl {
    /// TSF 通知 IME focus 状态变化。前台 = true,后台 = false。
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!("KeyEventSink::OnSetFocus foreground={}", fforeground.as_bool()));
        // 后台(切走 IME / 失焦)→ 结束 composition + 清 buffer + 隐藏候选窗。
        // 2026-09-01 两根因:
        //  (a) 切 IME 时 Deactivate 不触发,候选窗靠这里兜底隐藏;
        //  (b) 切走时未上屏的拼音字母残留 buffer,切回来后 buffer 非空 → 退格误删拼音
        //      而不删文档。切走时清 buffer + EndComposition,残留拼音随 composition 丢弃。
        if !fforeground.as_bool() {
            let inner = &self.this;
            crate::candidate_window::hide(&crate::candidate_window::global_state());
            // 切走/失焦 → 隐藏悬浮中/英状态条(仅 Prisir 激活时显示)。
            crate::status_bar::hide(&crate::status_bar::global_bar_state());
            // 切走/失焦 → 隐藏符号/emoji 面板。
            crate::panels::hide(&crate::panels::global_panel_state());
            let had_composition = inner.composition.lock().unwrap_or_else(|e| e.into_inner()).is_some();
            if had_composition {
                let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                let ctx_opt = inner.context.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(ctx) = ctx_opt {
                    let st = crate::edit_session::EditSessionState {
                        context: inner.context.clone(),
                        composition: inner.composition.clone(),
                        composition_range: inner.composition_range.clone(),
                    };
                    // 2026-09-02 改 EndComposition→CancelComposition:失焦丢弃未上屏拼音,
                    // 不把 zi 提交进文档(用户:切走后 zi 留在记事本是 bug,原本该没东西)。
                    let _ = crate::edit_session::run_edit_session(
                        tid, &ctx, st,
                        crate::edit_session::DocOp::CancelComposition,
                    );
                }
            }
            inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
            // R1(2026-12-05):失焦/切走 → commit 自缓冲作废。
            // 缓冲区里的"上一句"可能属于别的输入框/应用,此时联想必然是错的。
            {
                let h = inner.state.lock().unwrap_or_else(|e| e.into_inner()).engine_handle();
                crate::ffi::tsf_invalidate_context(h, 2 /* FocusLost */);
            }
        }
        Ok(())
    }

    /// TSF 询问"这个键你吃吗?"——比 OnKeyDown 先调。返 true 表示吃。
    /// **必须与 OnKeyDown 一致**:退格/空格/Esc/数字仅在打字(buffer/候选非空)才吃,
    /// 否则 OnTest 报吃 + OnKeyDown 放行 → TSF 矛盾丢键(2026-09-01 实测按键全无效)。
    fn OnTestKeyDown(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = wparam.0 as u16;
        // #104 诊断:逐键记录 OnTest 入口(字母丢键排查)。仅 dllentry_log 编译,发布零开销。
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!(
            "KEY OnTest vk=0x{:02X} ctrl={} alt={} shift={}",
            vk, ctrl_is_down(), alt_is_down(), shift_is_down()
        ));
        // 整个数字小键盘区(VK_NUMPAD0-9=0x60-0x69 + 运算符 *=0x6A +=0x6B -=0x6D .=0x6E /=0x6F)
        // 一律放行:只把 A-Z(0x41-0x5A)当字母键。小键盘 VK|0x20 会撞上字母(0x6A|0x20='j' ...
        // 0x6F|0x20='o'),2026-09-06 用户报「小键盘 /*-+ 出字母」—— 故覆盖整个 0x60-0x6F 区,
        // 即便未来字母判定放宽也不会吃掉小键盘任何键。
        if (0x60..=0x6F).contains(&vk) {
            return Ok(BOOL(0));
        }
        // 快捷造词热键(可配,默认 Ctrl+Alt+E):必须排在下面 Ctrl/Alt 放行**之前**,
        // 因为组合里含 Ctrl+Alt —— 先放行就永远收不到(2026-11-24 首版踩过)。
        if is_quick_add_hotkey(vk) {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("OnTestKeyDown: vk=0x{vk:02X} EAT(quick-add hotkey)"));
            return Ok(BOOL(1));
        }
        // 幽灵 composition 自愈(见 heal_stale_composition 注释)。必须在判「放行/吃」之前:
        // host 仍卡在 composition 里时,退格会被它吞掉,表现为「退格没反应」。
        TsfInputProcessor::heal_stale_composition(_pic, &self.this);
        // Ctrl/Alt 按下时:字母/数字/标点一律放行(组合键 Ctrl+C/V/Z、Alt+F4 等归 app),
        // 不进入拼音。这是「Ctrl 组合键失效」的修复(2026-09-02)。必须 OnTest/OnKeyDown 一致。
        if ctrl_is_down() || alt_is_down() {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("OnTestKeyDown: vk=0x{:02X} PASS(ctrl/alt down)", vk));
            return Ok(BOOL(0));
        }
        let (buf_empty, cands_empty, has_next, has_prev) = {
            let state = self.this.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.pinyin.buf.is_empty(),
                state.pinyin.candidates.is_empty(),
                state.pinyin.has_next_page(),
                state.pinyin.has_prev_page(),
            )
        };
        // 2026-09-09(#103 三轮):OnTest 必须与 OnKeyDown 的模式判定一致 — 英文模式标点要放行。
        // 读 IME 中/英模式传给 wants_key_state_full,否则英文模式标点被误吃丢键(记事本无输出)。
        let chinese_mode = *self.this.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner());
        // typing 只由 buffer 决定。旧代码用「候选非空」判 typing：退格删空 buffer 后，
        // 若引擎对空串仍返回候选（或候选尚未同步清掉），句号就被当翻页键吃掉、下一次
        // 退格又一边被吃一边放行，TSF 前后矛盾直接丢键。判定统一收进 wants_key_state_full。
        let _typing = !buf_empty;
        // #104 诊断:Shift+- 出 _ —— 记录 OnTest 时 shift 实时态与各判定量。
        #[cfg(feature = "dllentry_log")]
        if vk == 0xBD || vk == 0x10 {
            crate::com_class_factory::log_dll_entry(&format!(
                "DIAG OnTest vk=0x{:02X} shift={} chinese_mode={} typing={} has_prev={} buf_empty={} cands_empty={}",
                vk, shift_is_down(), chinese_mode, _typing, has_prev, buf_empty, cands_empty
            ));
        }
        // 吃/放行的唯一判定源：OnKeyDown 的特殊键分支调用同一个纯函数，
        // 不再在这里叠一层单独的 match，避免两处规则漂移。
        let want = TsfInputProcessor::wants_key_state_full(
            vk, buf_empty, cands_empty, has_next, has_prev, chinese_mode, shift_is_down(),
        );
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!(
            "OnTestKeyDown: vk=0x{:02X} want={} buf_empty={} cands_empty={}", vk, want, buf_empty, cands_empty
        ));
        Ok(BOOL::from(want))
    }

    fn OnTestKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        _wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        Ok(BOOL(0))
    }

    /// 真按键入口 — TSF 把按键给我们。返 true = 吃, false = 让 TSF 默认处理。
    ///
    /// T20 设计:
    ///   1. VK_SHIFT 走特殊路径:OnKeyDown 设 shift_held=true,OnKeyUp 清掉。
    ///      (吃 Shift 意味着用户不能用 Shift+Tab 之类系统快捷键,v0.8 暂时接受这限制)
    ///   2. 检查 pending_mode_change:LangBar OnClick 翻了模式 → 把旧 composition End 掉 + 清 buffer
    ///   3. 中文模式(默认 + Shift 松开):a-z 累积到 PinyinBuffer,显示在 composition range;
    ///      数字/空格选候选 → commit + EndComposition
    ///   4. 临时英文模式(Shift 按下 或 模式被翻成英文):字母直接 commit(InsertTextAtSelection)
    ///   5. 其它(wants_key false 的键):放行
    fn OnKeyDown(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = wparam.0 as u16;
        let inner = &self.this;

        // ITfTextEditSink 是 per-context 的:个别宿主不投 OnSetFocus,这里做兜底校验。
        // 已挂在同一个 context 时 sync_edit_sink 只比较两个指针,热路径开销可忽略。
        if let Some(ctx) = pic {
            self.sync_edit_sink(ctx);
        }
        // #104 诊断:逐键记录 OnKeyDown 入口。
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!(
            "KEY OnKeyDown vk=0x{:02X} mode={} ctrl={} alt={}",
            vk, *inner.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner()), ctrl_is_down(), alt_is_down()
        ));

        // 整个数字小键盘区(0x60-0x6F:数字 0x60-0x69 + 运算符 */+-. 0x6A-0x6F)一律放行,
        // 绝不当字母/候选选择键(2026-09-06 用户报「小键盘按出字母」;数字修好后 /*-+ 仍出
        // jklmno,因 vk|0x20 撞字母,故扩到 0x6F)。小键盘候选选择属可选增强,当前先保证
        // 数字与运算符正常上屏 —— 这是硬性正确性,优于复用小键盘选候选。
        if (0x60..=0x6F).contains(&vk) {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: vk=0x{:02X} NUMPAD PASS", vk));
            return Ok(BOOL(0));
        }

        // 2026-09-02 回删卡顿端到端定位:OnKeyDown 入口时间戳。
        #[cfg(feature = "dllentry_log")]
        let _kd_start = std::time::Instant::now();
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: vk=0x{:02X}", vk));

        // ───── 0. 快捷造词热键(可配,默认 Ctrl+Alt+E)─────
        // 放在 Shift/CapsLock/Ctrl 放行之前:组合含 Ctrl+Alt,晚一步就会被当组合键放行。
        if is_quick_add_hotkey(vk) {
            // 当前 composition 里打了一半的拼音字母当编码提示(影子输入法的做法)。
            let hint: String = {
                let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pinyin.buf.clone()
            };
            // 先把没提交的拼音收尾,否则造词窗口一开,host 里还挂着一截 composition。
            // Cancel 失败时句柄已由 cancel_composition 放回;不要强行 take,留给 heal 重试。
            if !hint.is_empty() {
                let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                let cancel_ok = if let Some(ctx) = TsfInputProcessor::get_active_ctx(pic, inner) {
                    let st = crate::edit_session::EditSessionState {
                        context: inner.context.clone(),
                        composition: inner.composition.clone(),
                        composition_range: inner.composition_range.clone(),
                    };
                    crate::edit_session::run_edit_session(
                        tid, &ctx, st, crate::edit_session::DocOp::CancelComposition,
                    ).is_ok()
                } else {
                    false
                };
                if cancel_ok {
                    inner.composition.lock().unwrap_or_else(|e| e.into_inner()).take();
                    inner.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
                }
                inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
                crate::candidate_window::hide(&crate::candidate_window::global_state());
            }
            crate::quick_add_window::open_with_hint(&hint);
            return Ok(BOOL::from(true)); // 吃
        }

        // 幽灵 composition 自愈(2026-11-25 修「回车提交英文后退格没反应」)。
        TsfInputProcessor::heal_stale_composition(pic, inner);

        // ───── 0. Shift 按下:只吃掉,状态由 shift_is_down() 实时查询 ─────
        if vk == 0x10 {
            eprintln!("[prisir_tsf] Shift DOWN");
            return Ok(BOOL::from(true)); // 吃
        }

        // ───── 0a. CapsLock 按下:翻转 中/英 模式,吃 ─────
        // 用户诉求(2026-09-01):按 Caps 切英文大写。翻转 is_chinese_mode,
        // 后续字母走 treat_as_english 分支(commit 大写)。不吃的话会触发系统 CapsLock 灯
        // 且字母仍走拼音 → 混乱。吃掉由我们独占模式切换。
        if vk == 0x14 {
            let new_mode = {
                let mut mode = inner.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner());
                *mode = !*mode;
                *mode
            };
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("CapsLock: is_chinese_mode={}", new_mode));
            // 同步任务栏指示器「中/英」compartment。
            let ptim = inner.tim.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(ptim) = ptim {
                let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                crate::conversion_mode::set_mode(&ptim, tid, new_mode);
            }
            // 搜狗联动:切中→中文标点,切英→英文标点(用户仍可按 。/. 按钮单独覆盖)。
            { *inner.is_chinese_punct.lock().unwrap_or_else(|e| e.into_inner()) = new_mode; }
            // 同步悬浮状态条显示(mode + 联动后的 punct)。
            crate::status_bar::refresh(&crate::status_bar::global_bar_state(), new_mode, new_mode, crate::status_bar::current_script_mode());
            return Ok(BOOL::from(true)); // 吃
        }

        // ───── 0b. LangBar 翻了模式 → EndComposition + 清 buffer ─────
        // 注(2026-09-01): 此处的 EndComposition 理论上也该走 edit session,但 LangBar
        // AddItem 当前失败(activate_inner 日志 0x80004005),pending_mode_change 永不会被
        // 置 true,此路径实际不可达。待 LangBar 修好后需改为 run_edit_session。
        if *inner.pending_mode_change.lock().unwrap_or_else(|e| e.into_inner()) {
            *inner.pending_mode_change.lock().unwrap_or_else(|e| e.into_inner()) = false;
            if let Some(comp) = inner.composition.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = unsafe { comp.EndComposition(TF_DEFAULT_SELECTION) };
            }
            inner.composition.lock().unwrap_or_else(|e| e.into_inner()).take();
            inner.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
            inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
            eprintln!("[prisir_tsf] pending_mode_change applied: composition ended, buffer cleared");
            // 不 return — 继续处理这个键
        }

        // ───── 0a'. Ctrl/Alt 按下:组合键放行给 app(与 OnTestKeyDown 一致),不进拼音 ─────
        // 必须放在字母/标点/特殊键处理之前,否则 Ctrl+C 的 C 会被当拼音累积。
        if ctrl_is_down() || alt_is_down() {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: vk=0x{:02X} PASS(ctrl/alt down)", vk));
            return Ok(BOOL(0));
        }

        // ───── 1. 决定当前是英文还是中文模式 ─────
        let mode = *inner.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner());
        let shift_held = shift_is_down(); // 实时查询,不用跟踪状态(防卡死)
        // 2026-09-09 修复(#103 回归):treat_as_english 只应作用于「字母」(Shift+字母=临时英文大写)。
        // 原先标点分支也用它判定(888 行 shift 时直接放行),导致 Shift+,/./? 全出英文符号、
        // map_punct 的 shift=true 分支(《》?:)永远拿不到 shift。拆成两个量:
        //   treat_letter_english —— 字母用(含 shift 临时英文);
        //   punct_english        —— 标点用(只看 IME 中/英模式,不看 shift;shift 交给 map_punct)。
        let treat_letter_english = !mode || shift_held;
        let punct_english = !mode;

        // ───── 2. 字母 a-z 处理 ─────
        // 必须先限定 vk ∈ A-Z(0x41-0x5A)再 |0x20 转小写!
        // 只靠 (vk|0x20).is_ascii_lowercase() 会把功能键误当字母:
        //   VK_F8=0x77 → 'w'、VK_F7=0x76 → 'v'、F1-F11(0x70-0x7A) → p..z,
        //   语音热键 F8 被吞进拼音候选栏(显示 w/wv、不上屏),就是这里漏了范围检查。
        // 与 OnTestKeyDown 的 wants_key_state_full(0x41..=0x5A) 保持一致,
        // 避免「OnTest 放行 + OnKeyDown 吞掉」的 TSF 矛盾丢键。
        let ch_lower_opt = TsfInputProcessor::vk_to_letter(vk);
        if let Some(ch) = ch_lower_opt {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("OnKeyDown letter '{}' mode={} shift_held={} treat_en={}", ch, mode, shift_held, treat_letter_english));
            if treat_letter_english {
                // 英文模式:默认小写,按住 Shift 才大写(对齐常规输入法/搜狗)。
                // 之前 CapsLock 切英文时无条件大写,违背「默认小写」直觉(2026-09-01 用户报)。
                let s = if shift_held {
                    ch.to_ascii_uppercase().to_string()
                } else {
                    ch.to_string()
                };
                TsfInputProcessor::commit_text(inner, pic, &s);
                return Ok(BOOL::from(true)); // 吃,不让 TSF 再 forward
            }
            // 中文模式:累积到 PinyinBuffer + 重查候选(纯状态机,不碰 document)
            // composition 只放纯拼音 buffer;候选列表走独立悬浮窗(不写进文档)。
            //
            // R1 光标精确检测(2026-12-05):新词第一个字母落下前,先确认光标还在上次上屏的位置。
            // 纯光标移动(鼠标点击别处、方向键)不产生 edit record,ITfTextEditSink 收不到,
            // 故用「上屏时记下的锚点」比对当前光标屏幕位置 —— 变了就作废语境缓冲。
            // 只在起笔时做一次,且 R1 关掉时完全不做(零开销)。
            {
                let (new_word, h) = {
                    let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    (st.pinyin.buf.is_empty(), st.engine_handle())
                };
                // 起笔 + 引擎就绪 + R1 开着,且缓冲里确实有上一句才值得比对 ——
                // 缓冲为空时作废是空操作,省掉这一次同步会话。
                if new_word && !h.is_null() && crate::ffi::tsf_rerank_strength(h) != 0
                    && crate::ffi::tsf_context_tail(h, 1).is_some()
                {
                    let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ctx) = TsfInputProcessor::get_active_ctx(pic, inner) {
                        if crate::edit_session::caret_moved_from_anchor(tid, &ctx) {
                            crate::ffi::tsf_invalidate_context(h, 0 /* CursorMoved */);
                            #[cfg(feature = "dllentry_log")]
                            crate::com_class_factory::log_dll_entry(
                                "OnKeyDown: caret moved since last commit -> invalidate context");
                        }
                    }
                }
            }
            let display: String;
            let cand_words: Vec<String>;
            {
                let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                // 引擎冷启动保护(2026-09-02):引擎没建好(query 必返空)时,中文模式下
                // 字母键直接吃掉,不进 buffer、不写 composition。否则字母经 UpdateComposition
                // 写进文档、候选却空 → 用户见「切换后打字上字母,等引擎建好才正常」。
                // 引擎建好(后台线程,VM 上 322MB idx 反序列化要几十秒)前打字会被吞,
                // 好过把字母写进文档后再也撤不回。
                let h = state.engine_handle();
                if h.is_null() {
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!(
                        "OnKeyDown letter '{}' eaten: engine not ready", ch));
                    return Ok(BOOL::from(true));
                }
                state.pinyin.on_char(ch);
                #[cfg(feature = "dllentry_log")]
                let t0 = std::time::Instant::now();
                // P0 中英文自动判定(2026-11-16):全拼→拼音;简拼/混拼看词库;
                // 一律不中→英文,候选只留原样字母。旧引擎 DLL 无此导出时自动退回拼音。
                let (cands, en) = crate::keystroke::query_and_classify(&state.pinyin, h);
                state.pinyin.english_passthrough = en;
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "OnKeyDown timing: query={:?} buf='{}' english={}", t0.elapsed(), state.pinyin.buf, en));
                // 2026-11-01: 击键时不再跑 smart_sentence / 插整句候选。
                // 原因:整句 DP 在中间态会返回半成品(zhonghuarenmingongh→中华人名哦),
                // 旧逻辑以 top_w+1 硬插 #1,把正确的词级首选挤到 #2 → 候选抖动。
                // 整句改到「空格上屏时」跑一次(0x20 分支),成句能力保留、列表稳定。
                state.pinyin.set_candidates(cands);
                display = state.pinyin.buf.clone();
                cand_words = state.pinyin.page_slice().iter().map(|c| c.word.clone()).collect();
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: buf='{}' cands={}", state.pinyin.buf, state.pinyin.candidates.len()));
            }

            // 用 edit session 建/刷 composition(TSF 规定 document 修改必须在 DoEditSession 里)。
            let ctx_opt = TsfInputProcessor::get_active_ctx(pic, inner);
            if let Some(ctx) = ctx_opt {
                let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                let st = crate::edit_session::EditSessionState {
                    context: inner.context.clone(),
                    composition: inner.composition.clone(),
                    composition_range: inner.composition_range.clone(),
                };
                let _r = crate::edit_session::run_edit_session(
                    tid, &ctx, st,
                    crate::edit_session::DocOp::UpdateComposition { display },
                );
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: edit_session UpdateComposition ok={}", _r.is_ok()));
                // 候选悬浮窗定位到光标下方并刷新内容。
                TsfInputProcessor::refresh_candidate_window(tid, &ctx, inner, &cand_words);
            } else {
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry("OnKeyDown: no active ctx for composition");
            }
            return Ok(BOOL::from(true)); // 吃
        }

        // ───── 2b. OEM 标点键:中文模式下做中/英标点映射,英文模式放行 ─────
        // wants_key_state 已对 OEM 键返 true(中文吃);此处按 mode 决定 commit 还是放行。
        if matches!(vk, 0xBA | 0xBB | 0xBC | 0xBD | 0xBE | 0xBF | 0xC0 | 0xDB | 0xDC | 0xDD | 0xDE) {
            // 2026-09-09(#103 回归核心修):此处改用 punct_english(只看 IME 中/英模式)。
            // 原先用 treat_as_english(含 shift_held),Shift 按下即放行,导致中文模式下
            // Shift+,/./? 直接出英文符号,map_punct 的 shift=true 全角分支(《》?:)永远不可达。
            // 现在中文模式不再因 shift 放行,shift 传进 map_punct 取全角上档。
            if punct_english {
                return Ok(BOOL(0)); // 英文模式:放行,系统出原生 ASCII 标点
            }
            let shift = shift_is_down(); // 实时查询
            // 空 buffer 时不做翻页：残留候选是旧状态，清掉后按标点处理。
            let typing = {
                let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.pinyin.buf.is_empty() {
                    state.pinyin.reset();
                    false
                } else {
                    true
                }
            };
            // 2026-12-06:打字中按标点/翻页键的处置全部交给 punct_action(纯函数,可单测)。
            //   Page(Next/Prev) → 翻页(`=` 下一页 / `-` 上一页,微软/搜狗同款)
            //   CommitThenPunct → 先上屏当前候选,再上屏标点(「你好，」顺序正确)
            //   PunctOnly       → 只上屏标点(不在打字)
            let action = TsfInputProcessor::punct_action(vk, shift, typing);
            if let PunctAction::Page(dir) = action {
                let paged = {
                    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    match dir {
                        PageDir::Next => state.pinyin.page_down(),
                        PageDir::Prev => state.pinyin.page_up(),
                    }
                };
                if paged {
                    let (cand_words, _cur_page, _total_pages) = {
                        let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        (
                            state.pinyin.page_slice().iter().map(|c| c.word.clone()).collect::<Vec<_>>(),
                            state.pinyin.page,
                            (state.pinyin.candidates.len() + crate::keystroke::CAND_PER_PAGE - 1) / crate::keystroke::CAND_PER_PAGE,
                        )
                    };
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!(
                        "PageTurn: vk=0x{:02X} -> page {}/{} cands={:?}", vk, _cur_page, _total_pages, cand_words));
                    let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ctx) = TsfInputProcessor::get_active_ctx(pic, inner) {
                        TsfInputProcessor::refresh_candidate_window(tid, &ctx, inner, &cand_words);
                    }
                    return Ok(BOOL::from(true)); // 吃
                }
                // 没翻动:正在打字(有候选)的翻页键 → **吃掉不动作**(对齐搜狗/微软拼音:
                // 末页再按 + 无效但不上屏符号、不丢键)。
                // 2026-09-02 根因:此处原 return BOOL(0) 放行,但 OnTest 对打字中的
                // 翻页键恒报「吃」→ TSF 认为键被 IME 接管,OnKeyDown 放行 = 键被丢弃。用户
                // 末页狂按 + 23 次全无反应(以为没翻到底)。改吃掉:OnTest 吃 + OnKeyDown 吃,
                // 前后一致,键不丢、符号也不上屏(打字中 +- 本就只为翻页)。
                let has_cands = !inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.candidates.is_empty();
                if has_cands {
                    return Ok(BOOL::from(true)); // 吃掉不动作
                }
                // 无候选 → 落回标点映射(下面按 PunctOnly 处理)。
            }
            let chinese_punct = *inner.is_chinese_punct.lock().unwrap_or_else(|e| e.into_inner());
            // #104 诊断:Shift+- 出 _ —— 记录 OnKeyDown 标点分支的关键判定量与映射结果。
            #[cfg(feature = "dllentry_log")]
            if vk == 0xBD {
                crate::com_class_factory::log_dll_entry(&format!(
                    "DIAG OnKeyDown vk=0xBD shift={} mode={} punct_english={} chinese_punct={} map={:?}",
                    shift, mode, punct_english, chinese_punct,
                    TsfInputProcessor::map_punct(vk, shift, chinese_punct)
                ));
            }
            if let Some(text) = TsfInputProcessor::map_punct(vk, shift, chinese_punct) {
                // 中文双引号开/闭交替(2026-09-09 #103 四轮):map_punct 无状态恒出开引号 ",
                // 这里按 quote_open_next 翻成开 " / 闭 ",对齐微软拼音 "" 成对。
                let text_owned: String = if chinese_punct && vk == 0xDE && shift {
                    let mut q = inner.quote_open_next.lock().unwrap_or_else(|e| e.into_inner());
                    let t = if *q { "\u{201C}".to_string() } else { "\u{201D}".to_string() };
                    *q = !*q;
                    t
                } else {
                    text.to_string()
                };
                // 打字中按标点(2026-12-06 修):先把当前候选上屏(等同按一次空格),
                // 再上屏标点 → 「你好，」顺序正确。
                // 旧实现直接 commit 标点,而 commit 走的是 DocOp::Commit —— 它会把**组合串
                // 整体替换**成标点,正在打的拼音与候选直接消失(用户:打标点像被吞了)。
                // 微软/搜狗的做法都是「先上屏词,再上屏标点」,这里对齐。
                if let PunctAction::CommitThenPunct = action {
                    if let SpecialResult::Commit(word) = TsfInputProcessor::handle_special(0x20, inner)
                    {
                        TsfInputProcessor::commit_candidate(inner, pic, &word);
                    }
                }
                TsfInputProcessor::commit_text(inner, pic, &text_owned);
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: punct vk=0x{:02X} -> '{}' (cn_punct={})", vk, text_owned, chinese_punct));
                return Ok(BOOL::from(true)); // 吃
            }
            return Ok(BOOL(0)); // 无映射 → 放行
        }

        // ───── 2c. Shift+数字:中文模式未打字时出中文符号(￥……( 等),对齐微软拼音 ─────
        // 必须在下面的 digit 分支(treat_letter_english 含 shift)之前,否则 shift+数字被当临时英文
        // 放行出 ASCII($ ^ ( _)。仅在中文模式 + 中文标点 + 无候选(没在选字)时接管;
        // 打字中(有候选)留给 digit 分支做候选选择,不抢。OnTest 对数字恒吃(见 wants_key_state_full),
        // 无候选时唯一动作就是这里上屏,故不依赖 buffer 空判断 —— 有候选时本段直接跳过即可。
        if shift_held && !punct_english && (0x30..=0x39).contains(&vk) {
            let no_cands = inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.candidates.is_empty();
            if no_cands {
                let chinese_punct = *inner.is_chinese_punct.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(text) = TsfInputProcessor::map_punct(vk, true, chinese_punct) {
                    TsfInputProcessor::commit_text(inner, pic, text);
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: shift+digit vk=0x{:02X} -> '{}'", vk, text));
                    return Ok(BOOL::from(true)); // 吃
                }
            }
        }

        // ───── 3. 数字 / 退格 / 空格 / Esc / 回车 / PgUp / PgDn(中文模式才吃) ─────
        // wants_key 包含 0x08 / 0x20 / 0x1B / 0x0D / 0x21 / 0x22 / 0x30..=0x39。
        // 0x21/0x22 以前只在 OnTest 里被当翻页键吃掉，OnKeyDown 却没有分支处理 →
        // 用户按 PgUp/PgDn 永远没反应，这是另一个「吃放不一致」丢键点。
        if TsfInputProcessor::wants_key(vk) {
            // 吃/放行必须与 OnTestKeyDown 用同一个纯函数判定。旧代码用含 shift 的
            // treat_letter_english：Shift+退格/空格/Esc/回车在 OnTest 报吃、这里放行，
            // TSF 直接丢键。现在统一走 wants_key_state_full。
            let (buf_empty, cands_empty, has_next, has_prev) = {
                let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    state.pinyin.buf.is_empty(),
                    state.pinyin.candidates.is_empty(),
                    state.pinyin.has_next_page(),
                    state.pinyin.has_prev_page(),
                )
            };
            if !TsfInputProcessor::wants_key_state_full(
                vk, buf_empty, cands_empty, has_next, has_prev, mode, shift_held,
            ) {
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!(
                    "OnKeyDown: vk=0x{:02X} PASS(shared decide)", vk));
                return Ok(BOOL(0));
            }
            let result = TsfInputProcessor::handle_special(vk, inner);
            let ctx_opt = TsfInputProcessor::get_active_ctx(pic, inner);
            let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                SpecialResult::Passthrough => {
                    // buffer 空、无候选。数字键在中文模式被 OnTest 恒吃(配合 2c 段),
                    // 普通数字(无 shift)在这里补 commit 半角数字本身,不能放行 —— 放行则
                    // OnTest 吃/OnKeyDown 放矛盾丢键(数字打不出)。shift+数字已在 2c 段处理完返回。
                    // 退格/空格/Esc/回车 buffer 空时 OnTest 本就放行,不会走到这。
                    if (0x30..=0x39).contains(&vk) {
                        if let Some(d) = char::from_u32(vk as u32) {
                            let s = d.to_string();
                            TsfInputProcessor::commit_text(inner, pic, &s);
                            #[cfg(feature = "dllentry_log")]
                            crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: digit commit '{}'", s));
                        }
                        return Ok(BOOL::from(true)); // 吃(与 OnTest 一致)
                    }
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!("OnKeyDown: vk=0x{:02X} passthrough (empty buf)", vk));
                    return Ok(BOOL(0));
                }
                SpecialResult::Commit(text) => {
                    // 上屏候选词:与「打字中按标点」共用 commit_candidate(2026-12-06)。
                    TsfInputProcessor::commit_candidate(inner, pic, &text);
                }
                SpecialResult::Repage => {
                    // 翻页:候选页变了,buffer/composition 不动,只重刷候选窗。
                    let cand_words = {
                        let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.pinyin.page_slice().iter().map(|c| c.word.clone()).collect::<Vec<_>>()
                    };
                    if let Some(ctx) = ctx_opt {
                        TsfInputProcessor::refresh_candidate_window(tid, &ctx, inner, &cand_words);
                    }
                }
                SpecialResult::Handled => {
                    // 退格删字母 / Esc 清空:buffer 变了。空 buffer → EndComposition + 隐藏候选窗;
                    // 非空 → 重刷 composition(只放纯 buffer)+ 刷新候选窗。
                    let (display, cand_words, buf_empty) = {
                        let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        (
                            state.pinyin.buf.clone(),
                            state.pinyin.page_slice().iter().map(|c| c.word.clone()).collect::<Vec<_>>(),
                            state.pinyin.buf.is_empty(),
                        )
                    };
                    if let Some(ctx) = ctx_opt {
                        let st = crate::edit_session::EditSessionState {
                            context: inner.context.clone(),
                            composition: inner.composition.clone(),
                            composition_range: inner.composition_range.clone(),
                        };
                        if vk == 0x1B || buf_empty {
                            // Esc 取消 / 退格删空:都需**清空 composition 文本再结束**。
                            // 2026-09-01 bug:退格删空走 EndComposition(不清文本),最后一个字母
                            // 残留在 range 里被 finalize 进文档,需多按一次退格。CancelComposition 先清文本。
                            // 2026-09-02 回删删空失败根因:失败不再静默吞。RequestEditSession 拿不到
                            // 写锁时 session 不执行,composition 残留 → 用户以为 z 删不掉。记日志暴露。
                            let _r = crate::edit_session::run_edit_session(
                                tid, &ctx, st,
                                crate::edit_session::DocOp::CancelComposition,
                            );
                            #[cfg(feature = "dllentry_log")]
                            if _r.is_err() {
                                crate::com_class_factory::log_dll_entry(
                                    "OnKeyDown: CancelComposition FAILED (composition NOT cleared!)");
                            }
                            crate::candidate_window::hide(&crate::candidate_window::global_state());
                        } else {
                            let _ = crate::edit_session::run_edit_session(
                                tid, &ctx, st,
                                crate::edit_session::DocOp::UpdateComposition { display },
                            );
                            TsfInputProcessor::refresh_candidate_window(tid, &ctx, inner, &cand_words);
                        }
                    }
                }
            }
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "OnKeyDown: vk=0x{:02X} TOTAL took={:.1}ms", vk, _kd_start.elapsed().as_secs_f64() * 1000.0));
            return Ok(BOOL::from(true)); // 吃(Handled/Commit 才到这)
        }

        // ───── 4. 其它键(系统键 / F1-F12 / 方向键 ...)放行 ─────
        Ok(BOOL(0))
    }

    fn OnKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = wparam.0 as u16;
        if vk == 0x10 {
            // Shift 状态改实时查询(shift_is_down),这里无需清跟踪状态。
            eprintln!("[prisir_tsf] Shift UP");
            return Ok(BOOL::from(true)); // 吃,跟 OnKeyDown 对称
        }
        Ok(BOOL(0))
    }

    /// 保留键(用户定义的 IME 快捷键) — v0.8 暂不实现。
    fn OnPreservedKey(
        &self,
        _pic: Option<&ITfContext>,
        _rguid: *const GUID,
    ) -> Result<BOOL> {
        Ok(BOOL(0))
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfThreadMgrEventSink — 监听 context 切换
// ──────────────────────────────────────────────────────────────────────

impl ITfThreadMgrEventSink_Impl for TsfInputProcessor_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Option<&ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, _pdim: Option<&ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    /// 焦点切换 — 必须更新 self.context,否则 OnKeyDown 用的句柄失效。
    fn OnSetFocus(
        &self,
        pdimfocus: Option<&ITfDocumentMgr>,
        _pdimprevfocus: Option<&ITfDocumentMgr>,
    ) -> Result<()> {
        let inner = &self.this;
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!("ThreadMgrEventSink::OnSetFocus has_dm={}", pdimfocus.is_some()));
        // 2026-09-02 修「失焦候选窗残留」:同 IME 内切应用焦点(不切输入法)走本回调,
        // 不走 KeyEventSink::OnSetFocus。pdimfocus=None(焦点离开本进程文档)时必须
        // 隐藏候选窗/状态条/面板 + 结束 composition + 清 buffer,否则候选窗残留显示
        // 旧页(真机:记事本打 zi 翻到第9页,切到 cmd/别的应用,候选窗仍挂「甾茈觜」)。
        if pdimfocus.is_none() {
            crate::candidate_window::hide(&crate::candidate_window::global_state());
            crate::status_bar::hide(&crate::status_bar::global_bar_state());
            crate::panels::hide(&crate::panels::global_panel_state());
            // 结束未上屏的 composition(zi 等),残留拼音随 composition 丢弃。
            // 2026-09-02 用 CancelComposition(先清空 range 再 End)而非 EndComposition(提交),
            // 否则 zi 会被 finalize 进记事本(用户:切走后 zi 应消失,不该留下)。
            if inner.composition.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
                let ctx_opt = inner.context.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(ctx) = ctx_opt {
                    let st = crate::edit_session::EditSessionState {
                        context: inner.context.clone(),
                        composition: inner.composition.clone(),
                        composition_range: inner.composition_range.clone(),
                    };
                    let _ = crate::edit_session::run_edit_session(
                        tid, &ctx, st,
                        crate::edit_session::DocOp::CancelComposition,
                    );
                }
            }
            inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
            // 焦点离开本文档 → 撤掉 ITfTextEditSink,避免旧 context 的回调继续进来。
            self.unadvise_edit_sink();
            // 语境缓冲同时作废(失焦=跨应用,上一句不可信)。
            {
                let h = inner.state.lock().unwrap_or_else(|e| e.into_inner()).engine_handle();
                crate::ffi::tsf_invalidate_context(h, 2 /* FocusLost */);
            }
            return Ok(());
        }
        let Some(dm) = pdimfocus else {
            return Ok(());
        };
        if let Ok(ctx) = unsafe { dm.GetTop() } {
            // 只更新 context 句柄(OnKeyDown 拿 composition 用)。
            // **不在此重装 KeyEventSink**: key sink 是 threadmgr 级,activate_inner 已装在
            // ptim 上,threadmgr 不变无需重订。此处再装到 ctx 上会返 0x80040202(见 activate_inner 注释)。
            inner.context.lock().unwrap_or_else(|e| e.into_inner()).replace(ctx.clone());
            // ITfTextEditSink 是 per-context 的:焦点换到新输入框必须换挂载点。
            self.sync_edit_sink(&ctx);
        }
        // 2026-09-03 修「点桌面悬浮栏消失后回不来」:pdimfocus=Some(焦点回到本进程文档)时
        // 重建悬浮状态条。失焦分支(none)里 status_bar::hide 是销毁窗口(2026-09-01 起),
        // 若此处不重建,点回记事本悬浮栏永远消失(旧版 hide 只 SW_HIDE 不销毁所以没事)。
        // bind_toggles 幂等(OnceLock);show 内部拿不到 bar 所有权会跳过,安全。
        {
            crate::status_bar::bind_toggles(
                inner.is_chinese_mode.clone(),
                inner.pending_mode_change.clone(),
                inner.is_chinese_punct.clone(),
            );
            let chinese = *inner.is_chinese_mode.lock().unwrap_or_else(|e| e.into_inner());
            let punct = *inner.is_chinese_punct.lock().unwrap_or_else(|e| e.into_inner());
            crate::status_bar::show(&crate::status_bar::global_bar_state(), chinese, punct, crate::status_bar::current_script_mode());
        }
        // 切焦点时清空拼音缓冲(否则可能把旧窗口的拼音串写到新窗口)
        inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
        Ok(())
    }

    fn OnPushContext(&self, _pic: Option<&ITfContext>) -> Result<()> {
        Ok(())
    }
    fn OnPopContext(&self, _pic: Option<&ITfContext>) -> Result<()> {
        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfLangBarItemSink — TSF 叫我们通知 LangBar item 状态变了
// ──────────────────────────────────────────────────────────────────────

impl ITfLangBarItemSink_Impl for TsfInputProcessor_Impl {
    /// TSF 通过 LangBarItemMgr 通知我们:LangBar 状态变了,要刷新显示。
    /// v0.8 简化:不主动推更新,反正 LangBar 自己会定期轮询 GetText/GetStatus。
    fn OnUpdate(&self, _dwflags: u32) -> Result<()> {
        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfCompositionSink — composition 被外部终止(比如 focus 切换)的回调
// ──────────────────────────────────────────────────────────────────────

impl ITfCompositionSink_Impl for TsfInputProcessor_Impl {
    /// composition 被终结时回调(v0.8 仅清本地的 composition 句柄,不做更多)。
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _pcomposition: Option<&ITfComposition>,
    ) -> Result<()> {
        let inner = &self.this;
        inner.composition.lock().unwrap_or_else(|e| e.into_inner()).take();
        inner.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
        inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
        eprintln!("[prisir_tsf] OnCompositionTerminated: cleared local composition handles");
        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// ITfTextEditSink — 每次 edit session 结束的回调(2026-12-05)
// ──────────────────────────────────────────────────────────────────────
//
// 用途:R1/R2 语境缓冲在「document 被我们之外的力量改了」时作废,
// 例如粘贴、撤销、别的输入法/组件改文档、宿主自身替换文本。
//
// 归因(区分自己的编辑 vs 外部编辑)全部交给
// `edit_session::end_edit_is_ours`(三级保守判定,见其注释)。
// **务必保持保守**:把自己的上屏误判成外部 → 每次上屏都清语境 → R1 静默失效,
// 这比漏作废一次严重得多。

impl ITfTextEditSink_Impl for TsfInputProcessor_Impl {
    fn OnEndEdit(
        &self,
        _pic: Option<&ITfContext>,
        ec: u32,
        record: Option<&ITfEditRecord>,
    ) -> Result<()> {
        if crate::edit_session::end_edit_is_ours(record, ec) {
            return Ok(());
        }
        let inner = &self.this;
        let h = inner.state.lock().unwrap_or_else(|e| e.into_inner()).engine_handle();
        if h.is_null() {
            return Ok(());
        }
        // reason 0 = CursorMoved:外部改动后「光标前一个字」已不是我们缓冲里的那个字,
        // 语境整体不可信。C ABI 里 0/1 只作埋点区分,判定逻辑同等对待。
        crate::ffi::tsf_invalidate_context(h, 0);
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(
            "TextEditSink::OnEndEdit: foreign edit -> invalidate context");
        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────
// TsfInputProcessor 业务方法 — 不属于 COM 接口,只供 _Impl 内部调用
// ──────────────────────────────────────────────────────────────────────

impl TsfInputProcessor {
    /// 决定是否吃某个键。OnTestKeyDown 与 OnKeyDown 的特殊键分支共用
    /// `wants_key_state_full`，这是避免 TSF 丢键的唯一判定源。
    ///
    /// 规则：
    ///   - 字母 a-z / Shift / CapsLock：总是吃。
    ///   - 退格 / 空格 / Esc / 回车：仅中文模式且 buffer 非空才吃。
    ///     **只看 buffer，不看候选**：空 buffer + 残留候选是历史丢键根源。
    ///   - 数字：中文模式恒吃（无候选时上屏数字本身），英文模式放行。
    ///   - PgUp/PgDn：中文模式、未按 Shift、buffer 非空且真有目标页才吃。
    ///   - OEM 标点：仅中文模式吃，Shift 上档由 map_punct 处理。
    pub(crate) fn wants_key_state(vk: u16, buf_empty: bool, cands_empty: bool) -> bool {
        // 无实时模式的旧调用点：按中文模式给 OEM 标点，与历史行为一致。
        Self::wants_key_state_full(vk, buf_empty, cands_empty, false, false, true, false)
    }

    /// 打字中按某个 OEM 标点键时该做什么 —— 单一事实源(OnKeyDown 与单测都用它)。
    ///
    /// 2026-12-06:这条规则原先散在 OnKeyDown 的两段分支里,`,` `.` 被当翻页键、
    /// 打字中标点会顶掉拼音,两处都很难被测出来。现在收敛成一个纯函数。
    ///
    /// 键位对照(Windows US 布局):0xBB=`=`、0xBC=`,`、0xBD=`-`、0xBE=`.`。
    ///
    /// - 打字中 + `-`/`=`(未按 Shift)→ 翻页(微软拼音/搜狗拼音同款);
    /// - 打字中 + 其它标点(`,` `.` `;` `:` `?` …)→ **先上屏当前候选再上屏标点**;
    /// - 不在打字 → 只上屏标点(Shift 走上档同理)。
    ///
    /// 历史上 `,`(0xBC) 与 `.`(0xBE) 也被当翻页键 —— 中文最常用的两个标点被占用,
    /// 打字中按它们只会翻候选页(用户报"按标点后候选栏跳出小嗯哼"),翻不动时还被吃掉,
    /// 于是**打字中根本打不出「，」「。」**;只有把拼音删空才能打出标点。
    pub(crate) fn punct_action(vk: u16, shift: bool, typing: bool) -> PunctAction {
        if typing && !shift {
            if let Some(dir) = TsfInputProcessor::paging_dir(vk) {
                return PunctAction::Page(dir);
            }
        }
        if typing {
            PunctAction::CommitThenPunct
        } else {
            PunctAction::PunctOnly
        }
    }

    /// 打字中(有候选)哪些键是**翻页键** —— 单一事实源(OnKeyDown 与单测都用它)。
    ///
    /// 2026-12-06 修复:历史上 `,`(0xBC) 与 `.`(0xBE) 也被当翻页键 —— 它们是中文最常用的
    /// 两个标点,打字中按「,」「。」只会翻候选页(用户报"按标点后候选栏跳出小嗯哼"),
    /// 翻不动时那两键还被吃掉,于是**打字中根本打不出「，」「。」**;只有把拼音删空
    /// (不在打字状态)才打得出标点 —— 这与用户观察到的"再打一个字再删掉就能打标点"完全吻合。
    /// 微软拼音与搜狗拼音都不用 `,` `.` 翻页,只用 `-` `=`,这里对齐。
    ///
    /// 键位对照(Windows US 布局,winuser.h):0xBB=`=`、0xBC=`,`、0xBD=`-`、0xBE=`.`。
    pub(crate) fn paging_dir(vk: u16) -> Option<PageDir> {
        match vk {
            0xBB => Some(PageDir::Next),
            0xBD => Some(PageDir::Prev),
            _ => None,
        }
    }

    /// 仅 A-Z(0x41-0x5A)→ 小写字母;其余 vk(功能键/小键盘/标点)一律 None。
    /// 2026-12-10:独立成纯函数以便单测 —— 历史上内联版只做 `(vk|0x20).is_ascii_lowercase()`,
    /// 把 VK_F8(0x77) 吞成 'w'、VK_F7(0x76) 吞成 'v'(语音 F8 热键失效根因)。
    pub fn vk_to_letter(vk: u16) -> Option<char> {
        if (0x41..=0x5A).contains(&vk) {
            char::from_u32((vk as u32) | 0x20).filter(|c| c.is_ascii_lowercase())
        } else {
            None
        }
    }

    /// 完整判定：`has_next/has_prev` 决定翻页键有没有目标页；
    /// `shift` 用于区分 0xBB/0xBD 的「翻页」与「标点上档」两种角色。
    /// 保持平铺 match 臂，不叠 guard + 宽 OR 臂（规避历史上的 rustc release 错编）。
    pub fn wants_key_state_full(
        vk: u16,
        buf_empty: bool,
        cands_empty: bool,
        has_next: bool,
        has_prev: bool,
        chinese_mode: bool,
        shift: bool,
    ) -> bool {
        // 保留参数以兼容调用点；「是否在打字」只由 buffer 决定，候选可能滞后于 buffer。
        let _ = cands_empty;

        // 翻页：只有在中文模式、未按 Shift、buffer 非空且真有目标页时才吃。
        // 这里与 handle_special 的 page_down/page_up 返回值严格一致；
        // PgUp/PgDn 以前被 OnTest 吃掉但 OnKeyDown 没有分支处理，属于确定的丢键点。
        // 2026-12-06:`,`(0xBC)与`.`(0xBE)不再出现在翻页表里 —— 它们是中文最常用的
        // 两个标点,被当翻页键会导致"打字中打不出「，」「。」"(见 paging_dir 注释)。
        // 键位对照:0x21=PgUp、0x22=PgDn、0xBB=`=`、0xBD=`-`。
        if chinese_mode && !shift && !buf_empty {
            let paging = match vk {
                0x22 => has_next,
                0x21 => has_prev,
                0xBB => has_next,
                0xBD => has_prev,
                _ => false,
            };
            if paging {
                return true;
            }
        }

        match vk {
            0x41..=0x5A | 0x10 | 0x14 => true, // A-Z / Shift / CapsLock
            0x08 | 0x20 | 0x1B | 0x0D => chinese_mode && !buf_empty,
            0x30..=0x39 => chinese_mode,
            // OEM 标点（含 0xBB/0xBD/0xBC/0xBE）：中文模式恒吃。
            // 翻不动时 OnKeyDown 吃掉不动作；Shift 时走 map_punct 上档，二者都吃。
            0xBA | 0xBB | 0xBC | 0xBD | 0xBE | 0xBF | 0xC0 | 0xDB | 0xDC | 0xDD | 0xDE => {
                chinese_mode
            }
            // 0x21/0x22（PgUp/PgDn）只有上面的 paging 分支会吃；翻不动就放行给宿主滚动。
            _ => false,
        }
    }

    /// OEM 标点键 → (中文标点, 英文标点)。shift 影响部分键(如 9→(, /→?)。
    /// 返回 None = 该键不做标点映射(放行)。
    pub fn map_punct(vk: u16, shift: bool, chinese_punct: bool) -> Option<&'static str> {
        // (vk, shift, 中英标点) → 符号
        // 2026-09-08 修复:zh 表原先多个键误填英文占位,按搜狗/微软补全为全角。
        // 2026-09-09 #104 根因修复:rustc 1.95.0 编译缺陷 —— 同一函数内出现两个同 discriminant
        // 的 `match vk`(zh 表 + en 表)、且臂值含多字节全角字符元组时,第一个 match 的部分臂
        // (0x34/0x36/0x39/0x30,此前二维元组写法下连 0xDB/0xDD/0xDC)被错误编译成落 `_ => None`。
        // 极简复现证实:单 match 正常,双 match 即触发;优化开关无关。这导致中文模式
        // Shift+数字 与 Shift+[ ] \ 静默丢键(吃了键却无映射 → commit None → 光标卡住)。
        // 根治:合并为**单个** `match vk` 返回 4 元组 (zh_unshift, zh_shift, en_unshift, en_shift),
        // 再按 (chinese_punct, shift) 二重选择 —— 只一个 match,彻底绕开该缺陷。
        // 每臂: 0xVK => (中不shift, 中shift, 英不shift, 英shift)
        let cell: (&str, &str, &str, &str) = match vk {
            0xBC => ("\u{FF0C}", "\u{300A}", ",", "<"),   // , 《
            0xBE => ("\u{3002}", "\u{300B}", ".", ">"),   // 。 》
            0xBF => ("/", "\u{FF1F}", "/", "?"),          // / ?
            0xBA => ("\u{FF1B}", "\u{FF1A}", ";", ":"),   // ; :
            0xDE => ("\u{2018}", "\u{201C}", "'", "\""),  // ' "(开闭交替由 OnKeyDown quote_open_next 处理)
            // 0xDB/0xDD/0xDC:中文模式不按 shift 出【】、;**按 shift 出英文上档 {}|** ——
            // 2026-09-09 #104 用户要求对齐微软/搜狗中文模式习惯(shift+括号出英文 {}|),
            // 而非此前"shift 也出【】、"。大量用户已养成 shift 出英文上档的习惯。
            0xDB => ("\u{3010}", "{", "[", "{"),          // [ 不shift=【 shift={
            0xDD => ("\u{3011}", "}", "]", "}"),          // ] 不shift=】 shift=}
            0xDC => ("\u{3001}", "|", "\\", "|"),         // \ 不shift=、 shift=|
            0xC0 => ("\u{00B7}", "\u{FF5E}", "`", "~"),   // · ~
            0xBD => ("-", "\u{2014}\u{2014}", "-", "_"),  // - 不shift=半角- shift=——
            0xBB => ("=", "+", "=", "+"),                 // = +
            // 数字键:中文模式 shift 出**全角**(用户实测微软/搜狗中文模式 Shift+数字=!@#￥%……&*()全角,
            // 纠正此前"半角"的错误假设);英文模式 shift 出半角 !@#$%^&*()。数字键不在 OEM 区;
            // 不 shift 的纯数字由 OnKeyDown digit 分支 commit 半角数字,这里 unshift 给半角数字兜底。
            0x31 => ("1", "\u{FF01}", "1", "!"),          // 1 ！
            0x32 => ("2", "\u{FF20}", "2", "@"),          // 2 ＠
            0x33 => ("3", "\u{FF03}", "3", "#"),          // 3 ＃
            0x34 => ("4", "\u{FFE5}", "4", "$"),          // 4 ￥
            0x35 => ("5", "\u{FF05}", "5", "%"),          // 5 ％
            0x36 => ("6", "\u{2026}\u{2026}", "6", "^"),  // 6 ……
            0x37 => ("7", "\u{FF06}", "7", "&"),          // 7 ＆
            0x38 => ("8", "\u{FF0A}", "8", "*"),          // 8 ＊
            0x39 => ("9", "\u{FF08}", "9", "("),          // 9 (
            0x30 => ("0", "\u{FF09}", "0", ")"),          // 0 )
            _ => return None,
        };
        Some(match (chinese_punct, shift) {
            (true, false) => cell.0,
            (true, true) => cell.1,
            (false, false) => cell.2,
            (false, true) => cell.3,
        })
    }

    /// 旧的无状态版本(仅按 VK 类型判断),保留给无需状态的调用点。
    /// 0x0D(回车,微软拼音式上屏字母)必须在此:OnTestKeyDown 走 wants_key_state_full
    /// 已含 0x0D,OnKeyDown 走本函数 — 两边不同步会导致「测试吃、按键丢」。
    pub(crate) fn wants_key(vk: u16) -> bool {
        matches!(
            vk,
            0x08 | 0x20 | 0x1B | 0x0D
                | 0x21 | 0x22 // PgUp / PgDn：OnTest 会吃，OnKeyDown 必须真处理
                | 0x14 | 0x30..=0x39 | 0x41..=0x5A
        )
    }

    /// OnKeyDown 拿 ITfContext 的优先级:OnKeyDown 的 `pic` 参数(TSF 给的当前 ctx)
    /// → fallback 到 self.context。
    pub(crate) fn get_active_ctx(
        pic: Option<&ITfContext>,
        inner: &TsfInputProcessor,
    ) -> Option<ITfContext> {
        // TSF 传入的 pic 是权威当前上下文；同步回缓存，避免 edit_session 里
        // 仍用旧 context 做 SetSelection/Commit，而按键判定用的是新 context。
        if let Some(ctx) = pic {
            *inner.context.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            Some(ctx.clone())
        } else {
            inner.context.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    /// 自愈:IME 认为「没在打字」,但 host 侧 composition 还挂着 → 收尾掉。
    ///
    /// 2026-11-25 用户报「中文状态下中途打英文按回车上屏后,编辑框卡住,退格没反应,
    /// 要选中再按 Del」的根因:
    ///   1. 有拼音缓冲时按 Enter → `DocOp::Commit` 走 edit session 提交原始字母并 EndComposition。
    ///      若这次 host 侧同步请求超时/被拒(Word、Electron 系、部分浏览器常见),
    ///      `comp.EndComposition` 没真正落地,host 仍认为「有个 composition 在编辑中」;
    ///   2. 而我们的 `pinyin.buf` 已经 reset 干净 → `buf_empty && cands_empty`;
    ///   3. 下一次退格进 OnTestKeyDown:按 `buf_empty` 判「不在打字」→ 报**不吃**,
    ///      OnKeyDown 也放行。但 host 侧正处在 composition 里,把退格当成
    ///      composition 编辑键消费掉(或直接丢弃) → 表现为「退格毫无反应」;
    ///   4. 用鼠标选中文字按 Del 能删,是因为选中会强制 host 结束/重置 composition。
    ///
    /// 处理:检测到这种「幽灵 composition」就先把它正常结束掉,再继续按键流程。
    /// 返 true = 确实清理了一个残留 composition。
    pub(crate) fn heal_stale_composition(pic: Option<&ITfContext>, inner: &TsfInputProcessor) -> bool {
        {
            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            // 还在打字(pinyin 缓冲或候选非空)→ 这是真 composition,不许动。
            if !st.pinyin.buf.is_empty() || !st.pinyin.candidates.is_empty() {
                return false;
            }
        }
        if inner.composition.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return false;
        }
        let Some(ctx) = TsfInputProcessor::get_active_ctx(pic, inner) else {
            return false;
        };
        let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
        let st = crate::edit_session::EditSessionState {
            context: inner.context.clone(),
            composition: inner.composition.clone(),
            composition_range: inner.composition_range.clone(),
        };
        // 用 EndComposition 而不是 Cancel:host 侧留着一份空的/已提交的 composition 时,
        // End 是唯一能让 host 干净退出的动作;Cancel 在部分 host 上会连带撤销提交内容。
        let r = crate::edit_session::run_edit_session(
            tid, &ctx, st, crate::edit_session::DocOp::EndComposition,
        );
        // 关键回归(相对 2026-11-25):失败时 end_composition 已把句柄放回等下次重试,
        // 这里若再无条件 take(),句柄丢光而 host 仍卡在 composition → 退格/标点永久无反应,
        // 必须选中文字才能解(用户 2026-11-28 复现的中英穿插卡死)。
        // 成功时 end_composition 已 take;这里再清一次作兜底即可。
        if r.is_err() {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(
                "heal_stale_composition: EndComposition FAIL,句柄保留等下次按键重试");
            return false;
        }
        inner.composition.lock().unwrap_or_else(|e| e.into_inner()).take();
        inner.composition_range.lock().unwrap_or_else(|e| e.into_inner()).take();
        crate::candidate_window::hide(&crate::candidate_window::global_state());
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry("heal_stale_composition: 清理了残留 composition");
        true
    }

    /// 处理非字母的"特殊键"——数字键选候选 / 空格选首位候选 / 退格删字符 / Esc 清空。
    /// 返回 Commit 上屏 / Handled 刷新了 buffer / Passthrough 放行给 app。
    pub(crate) fn handle_special(vk: u16, inner: &TsfInputProcessor) -> SpecialResult {
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        // 防御：buffer 空时任何残留候选都是旧状态（退格删空、提交失败、焦点切换都可能留下）。
        // 不清掉会让下一键的 OnTest/OnKeyDown 依据陈旧候选做出错误决定。
        if state.pinyin.buf.is_empty()
            && matches!(vk, 0x08 | 0x20 | 0x1B | 0x0D | 0x21 | 0x22 | 0x30..=0x39)
        {
            state.pinyin.reset();
        }
        match vk {
            0x0D => {
                // 回车(2026-09-04 微软拼音式):有拼音缓冲 → 把已输入字母原样上屏(不选候选),
                // 方便偶尔输入几个字母;无缓冲 → 放行给 app(正常回车换行)。
                if state.pinyin.buf.is_empty() {
                    SpecialResult::Passthrough
                } else {
                    let raw = state.pinyin.buf.clone();
                    state.pinyin.on_escape(); // 清缓冲+候选,不学习
                    SpecialResult::Commit(raw)
                }
            }
            0x08 => {
                // 退格:buffer 非空 → 删字母吃键;buffer 空 → 放行给记事本删文档。
                if state.pinyin.on_backspace() {
                    // 删空后绝对不要再拿空串查引擎：引擎对空串可能给出默认候选，
                    // 于是「空 buffer + 非空候选」让 OnTest 吃退格/句号、OnKeyDown 放行/空转，
                    // TSF 收到矛盾信号直接丢键（用户表现为标点、退格偶尔全死）。
                    if state.pinyin.buf.is_empty() {
                        state.pinyin.reset();
                        return SpecialResult::Handled;
                    }
                    let h = state.engine_handle();
                    #[cfg(feature = "dllentry_log")]
                    let t0 = std::time::Instant::now();
                    // P0:退格后同样重判中英(删成英文尾部时应即时切回原样字母)
                    let (cands, en) = crate::keystroke::query_and_classify(&state.pinyin, h);
                    state.pinyin.english_passthrough = en;
                    #[cfg(feature = "dllentry_log")]
                    crate::com_class_factory::log_dll_entry(&format!(
                        "Backspace: buf='{}' query={:?} cands={} english={}", state.pinyin.buf, t0.elapsed(), cands.len(), en));
                    // 2026-11-01: 退格与字母键一致,击键不再跑/插 smart_sentence。
                    state.pinyin.set_candidates(cands);
                    SpecialResult::Handled
                } else {
                    SpecialResult::Passthrough
                }
            }
            0x20 => {
                // 空格:buffer 空(没在打字)→ 放行上屏空格;有 buffer → 选候选。
                if state.pinyin.buf.is_empty() {
                    SpecialResult::Passthrough
                } else {
                    let h = state.engine_handle();
                    // P0(2026-11-16):英文直通时不上屏候选、不学习,直接上屏原样字母。
                    // on_space() 内部会 reset(),先把标志读出来。
                    let english = state.pinyin.english_passthrough;
                    let buf_snap = state.pinyin.buf.clone(); // on_space 会 reset,先快照 buf 供 learn
                    // 2026-11-25 用户报「候选窗显示 雅可比猜想,按空格却上屏 有啊可比出现」:
                    // 这里原先在空格上屏前跑一次 smart_sentence 并**替换**空格会选中的候选。
                    // 那是「所见 ≠ 所得」的根源 —— 候选窗里的 5 字词被 6 字乱句顶掉,
                    // 还把这个乱句当成用户选择学进词库(`yakebicx → 有啊可比出现`)。
                    // 用户决策:中间层直接删掉。上屏规则现在只有一条:
                    //   **空格上屏的永远是候选窗第 1 行那个词**(on_space 返回 candidates[0])。
                    // 整句能力不丢:需要整句时由引擎把整句作为**可见候选**给出
                    // (engine::with_sentence_head),用户看得见再选,不存在暗中替换。
                    //
                    // 学习也只学「确实在候选窗里出现过的那条」(WYSIWYG),避免学进
                    // 用户没选过的串。on_space 会 reset,所以先快照当前页候选。
                    let shown: Vec<String> = state
                        .pinyin
                        .candidates
                        .iter()
                        .map(|c| c.word.clone())
                        .collect();
                    // R2:记录空格将选中的是否为短语候选(on_space 会 reset,先取标记)。
                    // 短语刻意不进空格首选(追加在末位),这里理论上恒为 false,保留兜底。
                    let space_is_phrase = state.pinyin.candidates.first().is_some_and(|c| c.is_phrase);
                    match state.pinyin.on_space() {
                        Some(t) => {
                            if space_is_phrase {
                                if !h.is_null() { crate::ffi::tsf_phrase_accepted(h, &t); }
                            } else if !h.is_null() {
                                crate::ffi::tsf_phrase_dismissed(h);
                            }
                            // 学习:把选中词与本次拼音关联提频(2026-09-02 修「频率没效果」)。
                            // 英文原样上屏不学(否则英文单词会被写进用户词库);
                            // 不在候选快照里的串(词库无候选时 on_space 直接把拼音原样上屏)也不学。
                            let learnable = !english && shown.iter().any(|w| *w == t);
                            if learnable {
                                if let (Ok(inp), Ok(sel)) = (
                                    std::ffi::CString::new(buf_snap),
                                    std::ffi::CString::new(t.clone()),
                                ) {
                                    if !h.is_null() {
                                        crate::ffi::prisir_tsf_learn(h, inp.as_ptr(), sel.as_ptr());
                                    }
                                }
                            }
                            SpecialResult::Commit(t)
                        }
                        None => SpecialResult::Passthrough,
                    }
                }
            }
            0x1B => {
                // Esc:有 buffer → 清空取消;无 buffer → 放行给 app。
                if state.pinyin.buf.is_empty() {
                    SpecialResult::Passthrough
                } else {
                    state.pinyin.on_escape();
                    SpecialResult::Handled
                }
            }
            0x30..=0x39 => {
                // 数字 1-9:有候选 → 选;无 → 放行(让数字上屏)。
                if state.pinyin.buf.is_empty() {
                    SpecialResult::Passthrough
                } else {
                    let h = state.engine_handle();
                    let buf_snap = state.pinyin.buf.clone(); // on_digit 会 reset,先快照 buf 供 learn
                    // 修「翻页选错字」(2026-09-02):用候选窗**实际显示**的页选词,而非 self.page。
                    // 候选窗显示哪页,数字键就选哪页 —— 所见即所选。候选窗还没刷新过(无快照)
                    // 时退化为 self.page(当前页)。
                    let cand_page = {
                        let cs = crate::candidate_window::global_state();
                        let g = cs.lock().unwrap_or_else(|e| e.into_inner());
                        let s = g.borrow();
                        if !s.candidates.is_empty() { s.page } else { state.pinyin.page }
                    };
                    // R2:先看这个数字位是不是短语候选(on_digit 会 reset,先取标记)。
                    let n = (vk - 0x30) as u8;
                    let pick_idx = state.pinyin.row_offset + (n.saturating_sub(1)) as usize;
                    let picked_is_phrase = state.pinyin.candidates.get(pick_idx).is_some_and(|c| c.is_phrase);
                    match state.pinyin.on_digit_at_page(n, cand_page) {
                        Some(t) => {
                            if picked_is_phrase {
                                if !h.is_null() { crate::ffi::tsf_phrase_accepted(h, &t); }
                            } else if !h.is_null() {
                                crate::ffi::tsf_phrase_dismissed(h);
                            }
                            if let (Ok(inp), Ok(sel)) = (
                                std::ffi::CString::new(buf_snap),
                                std::ffi::CString::new(t.clone()),
                            ) {
                                if !h.is_null() {
                                    crate::ffi::prisir_tsf_learn(h, inp.as_ptr(), sel.as_ptr());
                                }
                            }
                            SpecialResult::Commit(t)
                        }
                        None => SpecialResult::Passthrough,
                    }
                }
            }
            // 翻页键(2026-09-02 迁移自外挂式):PageDown(0x22)/+ 下一页,PageUp(0x21)/- 上一页。
            // 仅在真有目标页时吃,否则放行(让 +/- 上屏符号、PgUp/PgDn 归 app 滚动)。
            0x22 | 0xBB => {
                if state.pinyin.page_down() { SpecialResult::Repage } else { SpecialResult::Passthrough }
            }
            0x21 | 0xBD => {
                if state.pinyin.page_up() { SpecialResult::Repage } else { SpecialResult::Passthrough }
            }
            _ => SpecialResult::Passthrough,
        }
    }

    /// 刷新候选悬浮窗:查询光标屏幕坐标 → 定位到光标下方 → 更新候选内容。
    /// 坐标查询失败(无 composition / view 拿不到)→ 退化为当前鼠标位置。
    pub(crate) fn refresh_candidate_window(
        tid: u32,
        ctx: &ITfContext,
        inner: &TsfInputProcessor,
        _page_words: &[String], // 旧签名保留兼容,实际用全量候选
    ) {
        let state = crate::candidate_window::global_state();
        // 横排单行(2026-09-03):传全量候选 + row_offset(可视区首的全量索引)。
        let (all_words, page, row_offset) = {
            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.pinyin.candidates.iter().map(|c| c.word.clone()).collect::<Vec<_>>(),
                st.pinyin.page,
                st.pinyin.row_offset,
            )
        };
        if all_words.is_empty() {
            crate::candidate_window::hide(&state);
            return;
        }
        // R2:短语候选带 is_phrase 标记,候选窗据此加独立前缀。
        let phrase_flags: Vec<bool> = {
            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pinyin.candidates.iter().map(|c| c.is_phrase).collect()
        };
        // 精确光标矩形 (left, top, bottom)。top 供候选窗在屏幕底部时翻到光标上方。
        // GetTextExt 拿不到时退化到鼠标位置:top=bottom-18 模拟一行文字高度。
        let pos = crate::edit_session::query_caret_screen_pos(tid, ctx, inner.composition_range.clone())
            .or_else(|| {
                let mut p = windows::Win32::Foundation::POINT::default();
                unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p); }
                Some((p.x, p.y - 18, p.y + 20))
            });
        let Some((x, caret_top, y)) = pos else { return };
        let items: Vec<crate::candidate_window::CandItem> = all_words
            .iter()
            .enumerate()
            .map(|(i, w)| crate::candidate_window::CandItem {
                word: w.clone(),
                is_phrase: phrase_flags.get(i).copied().unwrap_or(false),
            })
            .collect();
        let buf = { inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.buf.clone() };
        crate::candidate_window::update(&state, &buf, items, row_offset, 0, x, caret_top, y, page);
    }

    /// 上屏一个**候选词**(空格语义):走 commit edit session 把组合串替换成该词并 EndComposition,
    /// 成功后喂引擎 commit 自缓冲(R1 语境)+ 清拼音缓冲 + 收候选窗。
    ///
    /// 2026-12-06 抽出:「空格上屏」与「打字中按标点(先上屏词再上屏标点)」共用这一条实现,
    /// 避免两处各写一份而漂移。标点路径尤其需要它 —— DocOp::Commit 会替换组合串,
    /// 必须先把词上屏掉,组合结束,后面的标点才会插到词的**后面**而不是顶掉拼音。
    pub(crate) fn commit_candidate(
        inner: &TsfInputProcessor,
        pic: Option<&ITfContext>,
        word: &str,
    ) -> bool {
        let Some(ctx) = TsfInputProcessor::get_active_ctx(pic, inner) else {
            return false;
        };
        // P2 简繁(2026-11-16):上屏前转换。引擎开关关着时原样返回,
        // 所以这里无条件调用即可,不需要在本侧再存一份状态。
        let text = {
            let h = inner.state.lock().unwrap_or_else(|e| e.into_inner()).engine_handle();
            crate::ffi::to_trad(h, word)
        };
        let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
        let st = crate::edit_session::EditSessionState {
            context: inner.context.clone(),
            composition: inner.composition.clone(),
            composition_range: inner.composition_range.clone(),
        };
        let r = crate::edit_session::run_edit_session(
            tid, &ctx, st,
            crate::edit_session::DocOp::Commit { text: text.clone() },
        );
        #[cfg(feature = "dllentry_log")]
        crate::com_class_factory::log_dll_entry(&format!(
            "OnKeyDown: edit_session Commit '{}' ok={}", text, r.is_ok()));
        if r.is_err() {
            // 失败保留拼音(用户已看见的候选/字母不能被无声吞掉)。
            return false;
        }
        // R1(2026-12-05):上屏成功 → 喂入引擎的 commit 自缓冲。
        // 引擎侧只保留 CJK 字符,英文/标点/数字自动不进语境。
        {
            let h = inner.state.lock().unwrap_or_else(|e| e.into_inner()).engine_handle();
            crate::ffi::tsf_commit_text(h, &text);
        }
        inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
        crate::candidate_window::hide(&crate::candidate_window::global_state());
        true
    }

    /// 调 ITfInsertAtSelection::InsertTextAtSelection 把 text 写到当前 context。
    /// UTF-16 编码由 `&[u16]` 承载(windows-rs 0.58 签名)。
    /// 返回 true = 文本确实提交成功。失败时保留拼音缓冲，不把用户输入无声吞掉。
    pub(crate) fn commit_text(
        inner: &TsfInputProcessor,
        pic: Option<&ITfContext>,
        text: &str,
    ) -> bool {
        // 优先用 TSF 本次给的 context，不再只读缓存的 inner.context。
        let Some(ctx) = TsfInputProcessor::get_active_ctx(pic, inner) else {
            eprintln!("[prisir_tsf] commit_text: no context");
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry("commit_text: no context");
            return false;
        };
        let tid = *inner.client_tid.lock().unwrap_or_else(|e| e.into_inner());
        let st = crate::edit_session::EditSessionState {
            context: inner.context.clone(),
            composition: inner.composition.clone(),
            composition_range: inner.composition_range.clone(),
        };
        let r = crate::edit_session::run_edit_session(
            tid, &ctx, st,
            crate::edit_session::DocOp::Commit { text: text.to_string() },
        );
        match r {
            Ok(()) => {
                eprintln!("[prisir_tsf] committed: {text}");
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!("commit_text: '{}' OK", text));
                inner.state.lock().unwrap_or_else(|e| e.into_inner()).pinyin.reset();
                true
            }
            Err(e) => {
                eprintln!("[prisir_tsf] commit_text edit session failed: {e}");
                #[cfg(feature = "dllentry_log")]
                crate::com_class_factory::log_dll_entry(&format!("commit_text: '{}' FAIL {e}", text));
                false
            }
        }
    }
}

#[cfg(test)]
mod punct_map_tests {
    use super::TsfInputProcessor as T;
    // 中文标点(chinese_punct=true)下 Shift+数字 / OEM 键的映射断言。
    // 对齐微软拼音中文模式:#103 修复,#104 回归排查用(功能级,不依赖二进制字节搜索)。
    #[test]
    fn zh_shift_digits_and_oem() {
        // 中文模式 shift+数字 → 全角(用户实测微软/搜狗:!@#￥%……&*()全角)
        assert_eq!(T::map_punct(0x31, true, true), Some("\u{FF01}")); // 1 -> ！
        assert_eq!(T::map_punct(0x32, true, true), Some("\u{FF20}")); // 2 -> ＠
        assert_eq!(T::map_punct(0x33, true, true), Some("\u{FF03}")); // 3 -> ＃
        assert_eq!(T::map_punct(0x34, true, true), Some("\u{FFE5}")); // 4 -> ￥
        assert_eq!(T::map_punct(0x35, true, true), Some("\u{FF05}")); // 5 -> ％
        assert_eq!(T::map_punct(0x36, true, true), Some("\u{2026}\u{2026}")); // 6 -> ……
        assert_eq!(T::map_punct(0x37, true, true), Some("\u{FF06}")); // 7 -> ＆
        assert_eq!(T::map_punct(0x38, true, true), Some("\u{FF0A}")); // 8 -> ＊
        assert_eq!(T::map_punct(0x39, true, true), Some("\u{FF08}")); // 9 -> (
        assert_eq!(T::map_punct(0x30, true, true), Some("\u{FF09}")); // 0 -> )
        // 中文模式不按 shift 出【】、(顿号);按 shift 出英文上档 {}|(对齐用户习惯,#104)
        assert_eq!(T::map_punct(0xDB, false, true), Some("\u{3010}")); // [ -> 【
        assert_eq!(T::map_punct(0xDD, false, true), Some("\u{3011}")); // ] -> 】
        assert_eq!(T::map_punct(0xDC, false, true), Some("\u{3001}")); // \ -> 、
        assert_eq!(T::map_punct(0xDB, true, true), Some("{"));  // Shift+[ -> {
        assert_eq!(T::map_punct(0xDD, true, true), Some("}"));  // Shift+] -> }
        assert_eq!(T::map_punct(0xDC, true, true), Some("|"));  // Shift+\ -> |
        assert_eq!(T::map_punct(0xBD, true, true), Some("\u{2014}\u{2014}")); // Shift+- -> ——
        assert_eq!(T::map_punct(0xBD, false, true), Some("-")); // - -> 半角-
        // 英文模式 shift → 半角(用户实测英文模式半角)
        assert_eq!(T::map_punct(0x31, true, false), Some("!"));
        assert_eq!(T::map_punct(0x35, true, false), Some("%"));
        assert_eq!(T::map_punct(0x38, true, false), Some("*"));
        assert_eq!(T::map_punct(0xDB, true, false), Some("{"));
        assert_eq!(T::map_punct(0xDD, true, false), Some("}"));
        assert_eq!(T::map_punct(0xDC, true, false), Some("|"));
        assert_eq!(T::map_punct(0x34, true, false), Some("$"));
    }

    // ── 2026-12-06:`,` `.` 不再是翻页键(用户报"打字中打不出标点,按了候选栏跳出小嗯哼") ──
    //
    // 根因:翻页键历史上占用了 `,`(0xBC)与 `.`(0xBE) —— 中文最常用的两个标点。
    // 打字中按它们只会翻候选页;翻不动时那两键还被吃掉 → 标点根本打不出来。
    // 微软拼音/搜狗拼音只用 `-` `=` 翻页,这里对齐。
    //
    // 键位对照(Windows US 布局):0xBB=`=`、0xBC=`,`、0xBD=`-`、0xBE=`.`。
    #[test]
    fn comma_and_period_are_not_paging_keys() {
        use super::PageDir;
        // 翻页键只剩 `-` `=`。
        assert_eq!(T::paging_dir(0xBB), Some(PageDir::Next)); // `=` 下一页
        assert_eq!(T::paging_dir(0xBD), Some(PageDir::Prev)); // `-` 上一页
        // 逗号/句号**不是**翻页键。
        assert_eq!(T::paging_dir(0xBC), None); // `,`
        assert_eq!(T::paging_dir(0xBE), None); // `.`
        // 其它键也不是。
        assert_eq!(T::paging_dir(0x22), None); // PgDn 走另一条路径
        assert_eq!(T::paging_dir(0x21), None); // PgUp
    }

    #[test]
    fn vk_to_letter_rejects_function_keys() {
        // 回归测试:2026-12-10 语音热键 F8 被吞进拼音候选栏(显示 w/wv)。
        // VK_F1..F12 = 0x70..0x7B, |0x20 后正好落在 p..z 的 ASCII 上,
        // 旧实现只查 is_ascii_lowercase() 会把它们全当字母。
        assert_eq!(T::vk_to_letter(0x77), None, "VK_F8(0x77) 不能当字母 w");
        assert_eq!(T::vk_to_letter(0x76), None, "VK_F7(0x76) 不能当字母 v");
        for vk in 0x70u16..=0x7B {
            assert_eq!(T::vk_to_letter(vk), None, "功能键 {vk:#04X} 不能当字母");
        }
        // 小键盘区同样不能撞字母(历史上 0x6A|0x20='j')
        for vk in 0x60u16..=0x6F {
            assert_eq!(T::vk_to_letter(vk), None, "小键盘 {vk:#04X} 不能当字母");
        }
        // 真正的 A-Z 必须正常转换(大小写都归到小写)
        assert_eq!(T::vk_to_letter(0x41), Some('a'));
        assert_eq!(T::vk_to_letter(0x5A), Some('z'));
        assert_eq!(T::vk_to_letter(0x57), Some('w'), "真 W 键必须是 w");
    }

    #[test]
    fn comma_and_period_map_to_chinese_punctuation() {
        // 标点映射本身一直是对的(0xBC=，/《,0xBE=。/》),只是被翻页键挡住到不了。
        assert_eq!(T::map_punct(0xBC, false, true), Some("\u{FF0C}")); // ，」
        assert_eq!(T::map_punct(0xBC, true, true), Some("\u{300A}"));  // 《
        assert_eq!(T::map_punct(0xBE, false, true), Some("\u{3002}")); // 。
        assert_eq!(T::map_punct(0xBE, true, true), Some("\u{300B}"));  // 》
        // 英文标点档
        assert_eq!(T::map_punct(0xBC, false, false), Some(","));
        assert_eq!(T::map_punct(0xBE, false, false), Some("."));
    }

    // ── 2026-12-06:标点键的处置规则(打字中打不出「，」「。」的根因所在) ──
    //
    // 契约:
    //   打字中 + `,` `.` → CommitThenPunct(先上屏候选,再上屏标点),**不是**翻页;
    //   打字中 + `=` `-` → Page(翻页);
    //   不在打字 + 任意标点 → PunctOnly;
    //   按 Shift → PunctOnly(走上档,不翻页)。
    #[test]
    fn punct_action_rules() {
        use super::{PageDir, PunctAction};
        // 打字中:逗号/句号 → 先候选后标点(核心修复)
        assert_eq!(T::punct_action(0xBC, false, true), PunctAction::CommitThenPunct); // ,
        assert_eq!(T::punct_action(0xBE, false, true), PunctAction::CommitThenPunct); // .
        // 打字中:其它标点同样先候选后标点(旧实现会把拼音顶掉)
        assert_eq!(T::punct_action(0xBA, false, true), PunctAction::CommitThenPunct); // ;
        assert_eq!(T::punct_action(0xBF, false, true), PunctAction::CommitThenPunct); // /
        // 打字中:只有 `-` `=` 是翻页键
        assert_eq!(T::punct_action(0xBB, false, true), PunctAction::Page(PageDir::Next)); // =
        assert_eq!(T::punct_action(0xBD, false, true), PunctAction::Page(PageDir::Prev)); // -
        // 不在打字:只上屏标点
        assert_eq!(T::punct_action(0xBC, false, false), PunctAction::PunctOnly);
        assert_eq!(T::punct_action(0xBE, false, false), PunctAction::PunctOnly);
        // 按 Shift:走上档,不翻页
        assert_eq!(T::punct_action(0xBB, true, true), PunctAction::CommitThenPunct);
        assert_eq!(T::punct_action(0xBC, true, true), PunctAction::CommitThenPunct);
    }

    #[test]
    fn ontest_paging_agrees_with_paging_dir() {        // OnTest 的翻页判定必须与 paging_dir 一致,否则出现
        // 「OnTest 说吃 / OnKeyDown 放行或翻页」的吃放矛盾 → TSF 直接丢键
        // (历史上 0xBB/0xBE 与 0xBB/0xBD 两套键位就是这种漂移的产物)。
        // `=` 下一页:有下一页 → 吃;没有 → 仍吃(按标点语义走 "=")。
        assert!(T::wants_key_state_full(0xBB, false, false, true, false, true, false));
        assert!(T::wants_key_state_full(0xBB, false, false, false, false, true, false));
        // `-` 上一页:有上一页 → 吃。
        assert!(T::wants_key_state_full(0xBD, false, false, false, true, true, false));
        assert!(T::wants_key_state_full(0xBD, false, false, false, false, true, false));
        // 逗号/句号:无论有没有目标页,OnTest 都只当"中文标点"吃(不吃也不放行给 app)。
        assert!(T::wants_key_state_full(0xBC, false, false, true, true, true, false));
        assert!(T::wants_key_state_full(0xBE, false, false, true, true, true, false));
    }

    // #104 五轮:wants_key_state_full 对 0xBD/0xBB 在「空 buffer + 中文模式 + shift」下必须吃
    // (走标点出 ——/￥),不能因翻页臂 has_prev/has_next=false 放行。release 错编曾让
    // (0xBD,...,chinese_mode=true) 返 false → Shift+- 丢键出 _。此测试固化该契约。
    #[test]
    fn wants_key_punct_vs_paging_0xbd() {
        // 中文模式,空 buffer/无候选:
        // shift+0xBD → 吃(出 ——);shift+0xBB → 吃(出 ￥)
        assert!(T::wants_key_state_full(0xBD, true, true, false, false, true, true));
        assert!(T::wants_key_state_full(0xBB, true, true, false, false, true, true));
        // 未 shift+0xBD 无上一页 → 也吃(OnKeyDown 会 commit 半角 -;OnTest 必须与之一致,
        // 否则 吃放矛盾丢键。翻页仅当有上一页时才在 OnKeyDown 内部翻,但「吃」不变)
        assert!(T::wants_key_state_full(0xBD, true, true, false, false, true, false));
        // 未 shift 且有上一页 → 吃(翻页)
        assert!(T::wants_key_state_full(0xBD, false, false, false, true, true, false));
        // 英文模式:0xBD 一律放行(系统出 -/_)
        assert!(!T::wants_key_state_full(0xBD, true, true, false, false, false, true));
        assert!(!T::wants_key_state_full(0xBD, true, true, false, false, false, false));
    }

    // 回归：空 buffer + 残留候选不得再让退格/句号被吃；Shift 也不得让特殊键
    // 在 OnTest 报吃、OnKeyDown 放行；PgUp/PgDn 有目标页才吃。
    #[test]
    fn shared_decision_empty_buffer_and_shift() {
        // buf 空但候选非空（陈旧状态）：退格/空格/Esc/回车/句号一律放行。
        assert!(!T::wants_key_state_full(0x08, true, false, false, false, true, false));
        assert!(!T::wants_key_state_full(0x20, true, false, false, false, true, false));
        assert!(!T::wants_key_state_full(0x1B, true, false, false, false, true, false));
        assert!(!T::wants_key_state_full(0x0D, true, false, false, false, true, false));
        // 句号本身仍是中文标点，空 buffer 时也应吃（只是不再被误判为翻页键）。
        assert!(T::wants_key_state_full(0xBE, true, false, false, false, true, false));
        // PgUp/PgDn：有 buffer 且有目标页才吃；没有目标页就放行给宿主滚动。
        assert!(T::wants_key_state_full(0x21, false, false, false, true, true, false));
        assert!(T::wants_key_state_full(0x22, false, false, true, false, true, false));
        assert!(!T::wants_key_state_full(0x21, false, false, false, false, true, false));
        assert!(!T::wants_key_state_full(0x21, true, false, false, true, true, false));
        // Shift+退格在中文打字中必须吃（旧代码这里放行导致丢键）。
        assert!(T::wants_key_state_full(0x08, false, false, false, false, true, true));
        // 英文模式特殊键和数字都可放行。
        assert!(!T::wants_key_state_full(0x08, false, false, false, false, false, false));
        assert!(!T::wants_key_state_full(0x30, true, true, false, false, false, false));
        // 中文模式数字恒吃（空 buffer 时上屏数字本身）。
        assert!(T::wants_key_state_full(0x30, true, true, false, false, true, false));
    }
}