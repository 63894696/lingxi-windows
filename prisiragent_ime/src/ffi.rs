//! C ABI FFI 桥 — 动态加载 `prisir_ime.dll` + 暴露拼音查询接口给宿主(C / Python ctypes / Chromium Mojo)
//!
//! T3 阶段:本模块承担「拼音引擎进程外化」的核心桥梁。
//!   - `prisir_ime.dll` 由 `prisir_ime` crate 编出,在 Windows 上是真实的 Rust cdylib。
//!   - 本模块通过 `LoadLibraryA` + `GetProcAddress` 在运行时动态拉起,不在链接期静态耦合,
//!     这样 `prisiragent_ime` 单独编译不需要 `rusqlite`,与 D1 决策一致。
//!
//! 暴露给宿主的 5 个 C ABI:
//!   - `prisir_tsf_load_engine(db_path) -> handle`  — 加载词库
//!   - `prisir_tsf_query(handle, pinyin) -> json`    — 候选查询(JSON 数组)
//!   - `prisir_tsf_smart_sentence(handle, pinyin) -> str` — 整句首选
//!   - `prisir_tsf_free_string(s)`                  — 释放 query / smart 返回串
//!   - `prisir_tsf_free_engine(handle)`             — 释放引擎
//!
//! T2 阶段保留的两个接口(`prisir_tsf_version` / `prisir_tsf_echo`)继续导出,
//! 以兼容 T2 的最小烟囱测试。
//!
//! DLL 路径查找顺序(每次 `load_ime_dll()` 调用只走一次,后续走 `OnceLock` 缓存):
//!   1. `PRISIR_IME_DLL` 环境变量
//!   2. `%LOCALAPPDATA%\Prisir\Browser\prisir_ime.dll`
//!   3. 当前目录下的 `prisir_ime.dll`(开发期)
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::OnceLock;

use windows::core::PCSTR;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

// ============================================================
// 类型别名 — prisir_ime.dll 的 C ABI 签名(对齐 prisir_ime/src/ffi.rs)
// ============================================================

type FnLoad = unsafe extern "C" fn(*const c_char, i32) -> *mut c_void;
type FnQuery = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FnSmart = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FnLearn = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);
type FnFreeStr = unsafe extern "C" fn(*mut c_char);
type FnFree = unsafe extern "C" fn(*mut c_void);
// 学习词库管理(Step 2,2026-09-04):引擎侧新增 4 导出。
type FnUserList = unsafe extern "C" fn(*mut c_void) -> *mut c_char;
type FnUserAdd = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> i32;
type FnUserRemove = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> i32;
// 2026-11-25 清理误学词:只给词就能删(不需要知道当初的输入串)。
type FnUserRemoveValue = unsafe extern "C" fn(*mut c_void, *const c_char) -> i32;
type FnUserSearch = unsafe extern "C" fn(*mut c_void, *const c_char, i32) -> *mut c_char;
type FnUserClear = unsafe extern "C" fn(*mut c_void) -> i32;
// 快捷造词(2026-11-25):按 pos 插位的写入口 + 编码推导。
type FnUserAddPos = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, i64) -> i32;
type FnAutoCode = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FnWordPinyin = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
// 主词库搜索(只读)。
type FnDictSearch = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
// 主词库分页搜索 + 计数(2026-09-04 灵犀式分页)。
type FnDictSearchPage = unsafe extern "C" fn(*mut c_void, *const c_char, i32, i32) -> *mut c_char;
type FnDictCount = unsafe extern "C" fn(*mut c_void, *const c_char) -> i64;
// 词库黑/白名单(2026-11-17 接入 UI):引擎侧早有 6 个导出,一直没人调。
// 黑名单 = 彻底不出现在候选;白名单 = 候选里加权置顶(+10M,见引擎 WHITELIST_BONUS)。
type FnListMut2 = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> i32;
type FnListMut1 = unsafe extern "C" fn(*mut c_void, *const c_char) -> i32;
type FnListGet = unsafe extern "C" fn(*mut c_void) -> *mut c_char;
// 主库可写(2026-09-04,删/加/改权重)。
type FnMainDelete = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> i32;
type FnMainUpsert = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, i64) -> i32;
type FnMainMaxWeight = unsafe extern "C" fn(*mut c_void, *const c_char) -> i64;
// P0 中英文自动判定(2026-11-16):0=空 1=拼音 2=英文 3=单字母存疑。
type FnClassifyWith = unsafe extern "C" fn(*mut c_void, *const c_char, i32) -> i32;
// P2 简繁上屏前转换（原样模式时引擎原样返回）。
type FnToTrad = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
// P2 简繁模式读写（0=原样 1=简→繁 2=繁→简）。
type FnScript = unsafe extern "C" fn(*mut c_void) -> i32;
type FnSetScript = unsafe extern "C" fn(*mut c_void, i32);
type FnCycleScript = unsafe extern "C" fn(*mut c_void) -> i32;
// R1 词级重排(2026-12-05):旧引擎 DLL 无这些导出 → Option,缺则功能静默降级为关。
type FnSetRerank = unsafe extern "C" fn(*mut c_void, i32);
type FnRerankStrength = unsafe extern "C" fn(*mut c_void) -> i32;
type FnCommitText = unsafe extern "C" fn(*mut c_void, *const c_char);
type FnInvalidateCtx = unsafe extern "C" fn(*mut c_void, i32);
type FnCtxBackspace = unsafe extern "C" fn(*mut c_void, i32);
type FnContextTail = unsafe extern "C" fn(*mut c_void, i32) -> *mut c_char;
// R2 短语联想(2026-12-05):旧引擎 DLL 无这些导出 → Option,缺则静默降级。
type FnPhraseSuggest = unsafe extern "C" fn(*mut c_void) -> *mut c_char;
type FnSetPhraseCfg = unsafe extern "C" fn(*mut c_void, i32, i32, i32);
type FnPhraseNotify = unsafe extern "C" fn(*mut c_void);
type FnPhraseAccepted = unsafe extern "C" fn(*mut c_void, *const c_char);

// ============================================================
// ImeDll — 包装好的 DLL 句柄 + 函数指针集合
// ============================================================

pub(crate) struct ImeDll {
    /// 模块句柄(防泄漏,只在进程退出时释放,符合 COM in-proc server 生命周期)
    _handle: HMODULE,
    load: FnLoad,
    query: FnQuery,
    smart: FnSmart,
    learn: FnLearn,
    free_string: FnFreeStr,
    free: FnFree,
    // 学习词库管理(Step 2):旧引擎 DLL 可能没这 4 个导出 → Option,None 时词库管理窗口提示升级引擎。
    user_list: Option<FnUserList>,
    user_add: Option<FnUserAdd>,
    user_remove: Option<FnUserRemove>,
    user_remove_value: Option<FnUserRemoveValue>,
    user_search: Option<FnUserSearch>,
    user_clear: Option<FnUserClear>,
    /// 快捷造词(2026-11-25):旧引擎 DLL 没有这三个导出 → Option,造词窗口提示升级引擎。
    user_add_pos: Option<FnUserAddPos>,
    auto_code: Option<FnAutoCode>,
    word_pinyin: Option<FnWordPinyin>,
    dict_search: Option<FnDictSearch>,
    dict_search_page: Option<FnDictSearchPage>,
    dict_count: Option<FnDictCount>,
    main_delete: Option<FnMainDelete>,
    main_upsert: Option<FnMainUpsert>,
    main_max_weight: Option<FnMainMaxWeight>,
    /// 黑/白名单(2026-11-17):旧引擎 DLL 可能没有 → Option。
    blacklist_add: Option<FnListMut2>,
    blacklist_remove: Option<FnListMut1>,
    blacklist_get: Option<FnListGet>,
    whitelist_add: Option<FnListMut2>,
    whitelist_remove: Option<FnListMut1>,
    whitelist_get: Option<FnListGet>,
    /// P0:旧引擎 DLL 无此导出 → None 时候永远当拼音(不改变现有行为)。
    classify_with: Option<FnClassifyWith>,
    /// P2:旧引擎 DLL 无此导出 → None 时不做简繁转换。
    to_trad: Option<FnToTrad>,
    /// P2:模式读写。旧引擎 DLL 无此导出 → None，状态条按钮降级为不可用。
    script: Option<FnScript>,
    set_script: Option<FnSetScript>,
    cycle_script: Option<FnCycleScript>,
    /// R1 词级重排:旧引擎 DLL 无这些导出 → None 时功能静默关闭。
    set_rerank: Option<FnSetRerank>,
    rerank_strength: Option<FnRerankStrength>,
    commit_text: Option<FnCommitText>,
    invalidate_ctx: Option<FnInvalidateCtx>,
    ctx_backspace: Option<FnCtxBackspace>,
    context_tail: Option<FnContextTail>,
    /// R2 短语联想:旧引擎 DLL 无这些导出 → None 时静默关闭。
    phrase_suggest: Option<FnPhraseSuggest>,
    set_phrase_cfg: Option<FnSetPhraseCfg>,
    phrase_accepted: Option<FnPhraseAccepted>,
    phrase_dismissed: Option<FnPhraseNotify>,
}

// `HMODULE` 内部是 `*mut c_void`,不天然 Send/Sync。但本 IME 是进程内 COM 单线程服务,
// DLL 句柄 + 函数指针在初始化后只读,显式声明 Send/Sync 以装进 `OnceLock<Result<_, _>>`。
// SAFETY: ImeDll 初始化后所有字段不可变,只读访问是线程安全的(进程内 COM 也只一个 STA 线程)。
unsafe impl Send for ImeDll {}
unsafe impl Sync for ImeDll {}

// 静态单次缓存 — 一进程只 LoadLibrary 一次,后续直接拿函数指针。
// 用 `Result<ImeDll, String>` 是为了把加载错误永久缓存(避免每次调用都重 LoadLibrary)。
static IME_DLL: OnceLock<Result<ImeDll, String>> = OnceLock::new();

// ============================================================
// 公开 API — 给同 crate 其他模块调
// ============================================================

/// 拿到已加载的 ImeDll 引用(失败时 `Err(msg)` 永久缓存)。
/// 返回 `'static` 因为 OnceLock 内部数据生命周期为进程。
pub(crate) fn load_ime_dll() -> Result<&'static ImeDll, String> {
    IME_DLL
        .get_or_init(|| unsafe { try_load_ime_dll() })
        .as_ref()
        .map_err(|e| e.clone())
}

// ============================================================
// 加载逻辑
// ============================================================

unsafe fn try_load_ime_dll() -> Result<ImeDll, String> {
    let path = locate_ime_dll_path();
    #[cfg(feature = "dllentry_log")]
    crate::com_class_factory::log_dll_entry(&format!("try_load_ime_dll: path={path}"));
    let path_c = CString::new(path.clone()).map_err(|e| format!("bad dll path {path:?}: {e}"))?;

    // Windows 上 `PCSTR` 期望 `*const u8`(字节指针)。
    let h = LoadLibraryA(PCSTR(path_c.as_bytes_with_nul().as_ptr()))
        .map_err(|e| format!("LoadLibraryA({path}) failed: {e}"))?;

    // 拉所有需要的符号。任一缺失直接返回 Err,触发后续 5 个 FFI 一致返 null。
    macro_rules! sym {
        ($name:literal, $ty:ty) => {{
            let bytes = concat!($name, "\0").as_bytes();
            match GetProcAddress(h, PCSTR(bytes.as_ptr())) {
                Some(p) => std::mem::transmute::<_, $ty>(p as *const ()),
                None => return Err(format!("missing symbol: {}", $name)),
            }
        }};
    }

    // 学习词库管理 4 导出单独容忍缺失(Option):旧引擎 DLL 无这些符号时,
    // 核心打字 5 导出已齐仍可用,词库管理窗口另提示「引擎过旧请升级」。
    macro_rules! sym_opt {
        ($name:literal, $ty:ty) => {{
            let bytes = concat!($name, "\0").as_bytes();
            GetProcAddress(h, PCSTR(bytes.as_ptr()))
                .map(|p| std::mem::transmute::<_, $ty>(p as *const ()))
        }};
    }

    Ok(ImeDll {
        _handle: h,
        load: sym!("prisir_ime_load", FnLoad),
        query: sym!("prisir_ime_query", FnQuery),
        smart: sym!("prisir_ime_smart_sentence", FnSmart),
        learn: sym!("prisir_ime_learn", FnLearn),
        free_string: sym!("prisir_ime_free_string", FnFreeStr),
        free: sym!("prisir_ime_free", FnFree),
        user_list: sym_opt!("prisir_ime_user_list", FnUserList),
        user_add: sym_opt!("prisir_ime_user_add", FnUserAdd),
        user_remove: sym_opt!("prisir_ime_user_remove", FnUserRemove),
    user_remove_value: sym_opt!("prisir_ime_user_remove_value", FnUserRemoveValue),
    user_search: sym_opt!("prisir_ime_user_search", FnUserSearch),
        user_clear: sym_opt!("prisir_ime_user_clear", FnUserClear),
        user_add_pos: sym_opt!("prisir_ime_user_add_pos", FnUserAddPos),
        auto_code: sym_opt!("prisir_ime_auto_code", FnAutoCode),
        word_pinyin: sym_opt!("prisir_ime_word_pinyin", FnWordPinyin),
        dict_search: sym_opt!("prisir_ime_dict_search", FnDictSearch),
        dict_search_page: sym_opt!("prisir_ime_dict_search_page", FnDictSearchPage),
        dict_count: sym_opt!("prisir_ime_dict_count", FnDictCount),
        main_delete: sym_opt!("prisir_ime_main_delete", FnMainDelete),
        main_upsert: sym_opt!("prisir_ime_main_upsert", FnMainUpsert),
        main_max_weight: sym_opt!("prisir_ime_main_max_weight", FnMainMaxWeight),
        blacklist_add: sym_opt!("prisir_ime_add_blacklist", FnListMut2),
        blacklist_remove: sym_opt!("prisir_ime_remove_blacklist", FnListMut1),
        blacklist_get: sym_opt!("prisir_ime_get_blacklist", FnListGet),
        whitelist_add: sym_opt!("prisir_ime_add_whitelist", FnListMut2),
        whitelist_remove: sym_opt!("prisir_ime_remove_whitelist", FnListMut1),
        whitelist_get: sym_opt!("prisir_ime_get_whitelist", FnListGet),
        classify_with: sym_opt!("prisir_ime_classify_with", FnClassifyWith),
        to_trad: sym_opt!("prisir_ime_to_trad", FnToTrad),
        script: sym_opt!("prisir_ime_script", FnScript),
        set_script: sym_opt!("prisir_ime_set_script", FnSetScript),
        cycle_script: sym_opt!("prisir_ime_cycle_script", FnCycleScript),
        set_rerank: sym_opt!("prisir_ime_set_rerank_strength", FnSetRerank),
        rerank_strength: sym_opt!("prisir_ime_rerank_strength", FnRerankStrength),
        commit_text: sym_opt!("prisir_ime_commit_text", FnCommitText),
        invalidate_ctx: sym_opt!("prisir_ime_invalidate_context", FnInvalidateCtx),
        ctx_backspace: sym_opt!("prisir_ime_context_backspace", FnCtxBackspace),
        context_tail: sym_opt!("prisir_ime_context_tail", FnContextTail),
        phrase_suggest: sym_opt!("prisir_ime_phrase_suggestions", FnPhraseSuggest),
        set_phrase_cfg: sym_opt!("prisir_ime_set_phrase_config", FnSetPhraseCfg),
        phrase_accepted: sym_opt!("prisir_ime_phrase_accepted", FnPhraseAccepted),
        phrase_dismissed: sym_opt!("prisir_ime_phrase_dismissed", FnPhraseNotify),
    })
}

fn locate_ime_dll_path() -> String {
    // 2026-09-09(#104 六轮):环境变量也必须校验存在性 —— VM 残留 PRISIR_IME_DLL=C:\PrisirIME\
    // (目录已删)而不校验时,优先返回无效路径 → LoadLibrary 失败 → 引擎 null → 中文模式字母全吞。
    // 无效则落空,继续走下面候选循环找真实部署位置。
    if let Ok(p) = std::env::var("PRISIR_IME_DLL") {
        if !p.is_empty() && std::path::Path::new(&p).exists() { return p; }
    }
    // 部署态常见位置(2026-09-01): 引擎 DLL 实际部署在 C:\PrisirIME\prisir_ime.dll。
    // ctfmon/notepad 进程上下文里 LOCALAPPDATA 指向系统账号或不存在 Browser 子目录,
    // 导致默认路径找不到 → 候选恒 0。加部署目录 fallback,存在即用。
    for cand in [r"C:\PrisirIME\prisir_ime.dll", r"C:\Program Files\PrisirIME\prisir_ime.dll"] {
        if std::path::Path::new(cand).exists() {
            return cand.to_string();
        }
    }
    if let Ok(appdata) = std::env::var("LOCALAPPDATA") {
        return format!("{}\\Prisir\\Browser\\prisir_ime.dll", appdata);
    }
    "prisir_ime.dll".to_string()
}

/// 找 ciku.db 词库绝对路径(2026-09-01 新增)。
/// `prisir_ime_load(db_path=null)` 让引擎用默认路径,但引擎默认路径在 ctfmon/notepad
/// 上下文里找不到词库 → load 返 null(实测 handle_null=true)→ 候选恒 0。
/// 改为显式传绝对路径:先 PRISIR_CIKU_DB 环境变量,再几个部署常见位置,取第一个存在的。
pub(crate) fn locate_ciku_db() -> Option<CString> {
    if let Ok(p) = std::env::var("PRISIR_CIKU_DB") {
        if !p.is_empty() && std::path::Path::new(&p).exists() {
            return CString::new(p).ok();
        }
    }
    for cand in [
        r"C:\PrisirIME\models\ciku.db",
        r"C:\PrisirIME\ciku.db",
        r"C:\Program Files\PrisirIME\models\ciku.db",
    ] {
        if std::path::Path::new(cand).exists() {
            return CString::new(cand).ok();
        }
    }
    None
}

/// 用显式词库路径加载引擎(2026-09-01 新增,替代 engine_handle 里传 null)。
/// 找不到 ciku.db 时退化为传 null(让引擎用默认路径,保持原行为)。
pub(crate) fn load_engine_with_default_db() -> *mut std::ffi::c_void {
    match locate_ciku_db() {
        Some(db) => {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "load_engine_with_default_db: db={:?}", db));
            prisir_tsf_load_engine(db.as_ptr())
        }
        None => {
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry("load_engine_with_default_db: ciku.db NOT FOUND, fallback null");
            prisir_tsf_load_engine(std::ptr::null())
        }
    }
}

// ============================================================
// C ABI 导出 — prisir_tsf_*
// ============================================================

/// 加载词库。失败返 null(可能是 dll 缺、db 不存在、bad path)。
#[no_mangle]
pub extern "C" fn prisir_tsf_load_engine(db_path: *const c_char) -> *mut c_void {
    match load_ime_dll() {
        Ok(dll) => {
            // build_index=1(2026-09-02 修「翻页卡顿」): 启用引擎的全内存 Trie 索引。
            // 引擎 prisir_ime 自带 MemoryIndex(trie.rs)+ load_or_build_index(带 .idx 持久化
            // 缓存,指纹对上秒开,否则首次构建落盘)。之前传 0 → 每次按键走 SQLite,长拼音 11ms+
            // 卡顿;启用后前缀查询走内存,O(前缀长),对齐外挂式全内存 trie 体验。
            let h = unsafe { (dll.load)(db_path, 1) };
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!(
                "load_engine: dll_ok handle_null={} (build_index=1, mem-trie ON)", h.is_null()));
            h
        }
        Err(e) => {
            eprintln!("[prisir_tsf] load_ime_dll failed: {e}");
            #[cfg(feature = "dllentry_log")]
            crate::com_class_factory::log_dll_entry(&format!("load_engine: load_ime_dll FAIL {e}"));
            std::ptr::null_mut()
        }
    }
}

/// 候选查询。返 JSON 数组字符串,调用方须 `prisir_tsf_free_string` 释放。
/// 输入 / 输出都按 UTF-8 处理(与 `prisir_ime.dll` 一致)。
#[no_mangle]
pub extern "C" fn prisir_tsf_query(handle: *mut c_void, input: *const c_char) -> *mut c_char {
    match load_ime_dll() {
        Ok(dll) => unsafe { (dll.query)(handle, input) },
        Err(_) => std::ptr::null_mut(),
    }
}

/// P0 中英文自动判定(2026-11-16)。返回 0=空 1=拼音 2=英文 3=单字母存疑。
/// `exact_flag` 传 -1 = 让引擎自己判词库精确命中(推荐)。
/// ⚠️ 不要传候选数:query() 有模糊音/贪心兼底,候选数恒 >0,会把 hello/world 全判成拼音。
/// 旧 DLL 无此导出 → 恒返 1(拼音,行为不变)。
pub(crate) fn classify_with(handle: *mut c_void, input: &str, exact_flag: i32) -> i32 {
    if input.is_empty() {
        return 0;
    }
    let Ok(dll) = load_ime_dll() else {
        return 1;
    };
    let Some(f) = dll.classify_with else {
        return 1;
    };
    let Ok(c) = CString::new(input) else {
        return 1;
    };
    unsafe { f(handle, c.as_ptr(), exact_flag) }
}

/// P2 简繁（上屏前转换）。开关关闭时引擎原样返回，调用方无需判断开关。
/// 旧 DLL 无此导出 → 原样返回。
pub(crate) fn to_trad(handle: *mut c_void, text: &str) -> String {
    let dll = match load_ime_dll() {
        Ok(d) => d,
        Err(_) => return text.to_string(),
    };
    let Some(f) = dll.to_trad else {
        return text.to_string();
    };
    let Ok(c) = CString::new(text) else {
        return text.to_string();
    };
    let ptr = unsafe { f(handle, c.as_ptr()) };
    if ptr.is_null() {
        return text.to_string();
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    s
}

// ---------- P2 简繁模式读写 ----------

/// 当前简繁模式（0=原样 1=简→繁 2=繁→简）。旧 DLL 或空句柄返回 0。
pub(crate) fn script_mode(handle: *mut c_void) -> i32 {
    if handle.is_null() {
        return 0;
    }
    match load_ime_dll() {
        Ok(dll) => match dll.script {
            Some(f) => unsafe { f(handle) },
            None => 0,
        },
        Err(_) => 0,
    }
}

/// 设置简繁模式。旧 DLL 无操作。
pub(crate) fn set_script_mode(handle: *mut c_void, mode: i32) {
    if handle.is_null() {
        return;
    }
    if let Ok(dll) = load_ime_dll() {
        if let Some(f) = dll.set_script {
            unsafe { f(handle, mode) }
        }
    }
}

/// 循环切换简繁模式，返回新模式。旧 DLL 返回 0。
pub(crate) fn cycle_script_mode(handle: *mut c_void) -> i32 {
    if handle.is_null() {
        return 0;
    }
    match load_ime_dll() {
        Ok(dll) => match dll.cycle_script {
            Some(f) => unsafe { f(handle) },
            None => 0,
        },
        Err(_) => 0,
    }
}

/// 整句首选。返拼接整句字符串,调用方须 `prisir_tsf_free_string` 释放。
#[no_mangle]
pub extern "C" fn prisir_tsf_smart_sentence(handle: *mut c_void, input: *const c_char) -> *mut c_char {
    match load_ime_dll() {
        Ok(dll) => unsafe { (dll.smart)(handle, input) },
        Err(_) => std::ptr::null_mut(),
    }
}

/// 学习用户选择 — T3 阶段暂未在本侧用,T8 沙盒 E2E 时再走。
#[no_mangle]
pub extern "C" fn prisir_tsf_learn(handle: *mut c_void, input: *const c_char, selected: *const c_char) {
    if let Ok(dll) = load_ime_dll() {
        unsafe { (dll.learn)(handle, input, selected) };
    }
}

// ── R1 词级重排公开 API(2026-12-05)───────────────────────────────────
// 旧引擎 DLL 无对应导出时静默降级(功能关闭),不影响基础打字。

/// 设置重排强度(0关/1弱/2强)。返回是否成功(UI 据此提示"引擎过旧")。
pub(crate) fn tsf_set_rerank_strength(handle: *mut c_void, strength: i32) -> bool {
    match load_ime_dll() {
        Ok(dll) => match dll.set_rerank {
            Some(f) => { unsafe { f(handle, strength) }; true }
            None => false,
        },
        Err(_) => false,
    }
}

pub(crate) fn tsf_rerank_strength(handle: *mut c_void) -> i32 {
    match load_ime_dll() {
        Ok(dll) => dll.rerank_strength.map(|f| unsafe { f(handle) }).unwrap_or(0),
        Err(_) => 0,
    }
}

/// 候选上屏 → 写入自缓冲。仅中文候选调用。
pub(crate) fn tsf_commit_text(handle: *mut c_void, text: &str) {
    if let (Ok(dll), Ok(c)) = (load_ime_dll(), CString::new(text)) {
        if let Some(f) = dll.commit_text {
            unsafe { f(handle, c.as_ptr()) };
        }
    }
}

/// 上下文失效: reason 0=光标移动 1=删除 2=失焦 3=切应用 4=空闲。
pub(crate) fn tsf_invalidate_context(handle: *mut c_void, reason: i32) {
    if let Ok(dll) = load_ime_dll() {
        if let Some(f) = dll.invalidate_ctx {
            unsafe { f(handle, reason) };
        }
    }
}

// ── R2 短语联想公开 API(2026-12-05)───────────────────────────────────
// 旧引擎 DLL 无对应导出时静默降级(返回空列表),不影响基础打字。

/// 取短语联想候选。返回 Vec<String>,旧 DLL 无导出时为空。
pub(crate) fn tsf_phrase_suggestions(handle: *mut c_void) -> Vec<String> {
    let Ok(dll) = load_ime_dll() else { return Vec::new() };
    let Some(f) = dll.phrase_suggest else { return Vec::new() };
    let p = unsafe { f(handle) };
    let Some(s) = take_ts_string(p) else { return Vec::new() };
    serde_json::from_str(&s).unwrap_or_default()
}

/// 配置短语联想三元开关。返回是否成功。
pub(crate) fn tsf_set_phrase_config(
    handle: *mut c_void,
    enabled: i32,
    max_candidates: i32,
    max_iterations: i32,
) -> bool {
    match load_ime_dll() {
        Ok(dll) => match dll.set_phrase_cfg {
            Some(f) => { unsafe { f(handle, enabled, max_candidates, max_iterations) }; true }
            None => false,
        },
        Err(_) => false,
    }
}

/// 采纳了一条短语联想 → 连续次数 +1,并记录短语用于 30s 去重。
pub(crate) fn tsf_phrase_accepted(handle: *mut c_void, phrase: &str) {
    if let (Ok(dll), Ok(c)) = (load_ime_dll(), CString::new(phrase)) {
        if let Some(f) = dll.phrase_accepted {
            unsafe { f(handle, c.as_ptr()) };
        }
    }
}

/// 选了普通候选 → 连续次数清零。
pub(crate) fn tsf_phrase_dismissed(handle: *mut c_void) {
    if let Ok(dll) = load_ime_dll() {
        if let Some(f) = dll.phrase_dismissed {
            unsafe { f(handle) };
        }
    }
}

pub(crate) fn tsf_context_backspace(handle: *mut c_void, n: i32) {
    if let Ok(dll) = load_ime_dll() {
        if let Some(f) = dll.ctx_backspace {
            unsafe { f(handle, n) };
        }
    }
}

pub(crate) fn tsf_context_tail(handle: *mut c_void, n: i32) -> Option<String> {
    let dll = load_ime_dll().ok()?;
    let f = dll.context_tail?;
    crate::ffi::take_ts_string(unsafe { f(handle, n) })
}

/// 取 DLL 返回的 C 字符串并释放(内部工具,对齐 free_string 语义)。
fn take_ts_string(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe {
        if let Ok(dll) = load_ime_dll() {
            (dll.free_string)(p); // DLL 返回的串必须由 DLL 自己释放
        } else {
            drop(CString::from_raw(p));
        }
    }
    Some(s)
}

/// 释放 `prisir_tsf_query` / `_smart_sentence` 返回的字符串。
/// 优先走 dll 的 `prisir_ime_free_string`(因为它返回的是 dll 自己 CString::into_raw 的指针),
/// 仅当 dll 加载失败时退化为本地 CString 释放(兼容 T2 阶段 echo 串)。
#[no_mangle]
pub extern "C" fn prisir_tsf_free_string(s: *mut c_char) {
    if s.is_null() { return; }
    match load_ime_dll() {
        Ok(dll) => unsafe { (dll.free_string)(s) },
        Err(_) => unsafe { drop(CString::from_raw(s)); },
    }
}

/// 释放引擎句柄。失败时无操作。
#[no_mangle]
pub extern "C" fn prisir_tsf_free_engine(handle: *mut c_void) {
    if handle.is_null() { return; }
    if let Ok(dll) = load_ime_dll() {
        unsafe { (dll.free)(handle) };
    }
}

// ============================================================
// T2 兼容 — 这两个函数 T2 报告里已被外部测试程序引用,继续导出
// ============================================================

/// 返回版本字符串(调用方无须 free,生命周期为进程)。
#[no_mangle]
pub extern "C" fn prisir_tsf_version() -> *const c_char {
    // 静态 C 字符串,带 \0 终止符,作为进程内常量返回。
    concat!("prisiragent_ime 0.2.0 (T3 + ffi bridge to prisir_ime.dll)\0").as_ptr() as *const c_char
}

// ============================================================
// 学习词库管理 crate 内 API(Step 2 词库管理窗口用,2026-09-04)
// 惰性复用 load_engine_with_default_db() 拿到的引擎句柄(缓存于 OnceLock),
// 词库管理窗口无需自己再 LoadLibrary/加载词库。引擎过旧缺导出 → 返回 None。
// ============================================================

/// 惰性拿词库管理用引擎句柄(进程级缓存)。
/// 存 usize 而非 *mut c_void(原始指针非 Send/Sync,进不了 OnceLock)。
/// SAFETY: 句柄来自 Box::into_raw,引擎进程级常驻,读出后转回指针只读使用。
fn mgmt_engine() -> Option<*mut c_void> {
    static H: OnceLock<usize> = OnceLock::new();
    let h = *H.get_or_init(|| load_engine_with_default_db() as usize);
    if h == 0 { None } else { Some(h as *mut c_void) }
}

/// 学习词库管理是否可用(引擎 DLL 已加载且带 user_* 导出)。
pub(crate) fn user_dict_available() -> bool {
    match (load_ime_dll(), mgmt_engine()) {
        (Ok(dll), Some(_)) => dll.user_list.is_some(),
        _ => false,
    }
}

/// 列出全部学习词(JSON 数组字符串)。不可用/失败 → None。
pub(crate) fn user_dict_list_json() -> Option<String> {
    let dll = load_ime_dll().ok()?;
    let h = mgmt_engine()?;
    let f = dll.user_list?;
    let ptr = unsafe { f(h) };
    if ptr.is_null() {
        return Some("[]".to_string());
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    Some(s)
}

/// 手动加词。可用且成功 → true。
pub(crate) fn user_dict_add(pinyin: &str, word: &str) -> bool {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return false; };
    let Some(f) = dll.user_add else { return false; };
    let (Ok(p), Ok(w)) = (CString::new(pinyin), CString::new(word)) else { return false; };
    unsafe { f(h, p.as_ptr(), w.as_ptr()) == 1 }
}

/// 删除某条学习词,返回删除行数。不可用 → 0。
pub fn user_dict_remove(pinyin: &str, word: &str) -> i32 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let Some(f) = dll.user_remove else { return 0; };
    let (Ok(p), Ok(w)) = (CString::new(pinyin), CString::new(word)) else { return 0; };
    unsafe { f(h, p.as_ptr(), w.as_ptr()) }
}

/// 按词本身删除学习行(不传编码)。返回删除行数;旧 DLL 无此导出 → -1(调用方回退)。
pub fn user_dict_remove_value(word: &str) -> i32 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let Some(f) = dll.user_remove_value else { return -1; };
    let Ok(w) = CString::new(word) else { return 0; };
    unsafe { f(h, w.as_ptr()) }
}

/// 在用户词层搜索(子串)。返回 JSON 字符串 [{"key","value","weight"}]。
pub fn user_dict_search_json(term: &str, limit: i32) -> Option<String> {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return None; };
    let f = dll.user_search?;
    let Ok(t) = CString::new(term) else { return None; };
    let ptr = unsafe { f(h, t.as_ptr(), limit) };
    if ptr.is_null() { return None; }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    Some(s)
}

/// 清空全部学习记录。可用且成功 → true。
pub(crate) fn user_dict_clear() -> bool {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return false; };
    let Some(f) = dll.user_clear else { return false; };
    unsafe { f(h) == 1 }
}

// ── 快捷造词(2026-11-25)────────────────────────────────────────────────────
// 引擎侧写入口:`prisir_ime_user_add_pos` → `db.add_manual_word`,内部会写
// 「全拼主行 + 简拼别名行」,所以全拼/简拼/混拼三种打法都能命中同一个词。

/// 手工造词(指定候选位置)。引擎不支持 → false。
pub(crate) fn user_dict_add_pos(pinyin: &str, word: &str, pos: i64) -> bool {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return false; };
    let Some(f) = dll.user_add_pos else { return false; };
    let (Ok(p), Ok(w)) = (CString::new(pinyin), CString::new(word)) else { return false; };
    unsafe { f(h, p.as_ptr(), w.as_ptr(), pos.clamp(1, 50)) == 1 }
}

/// 引擎自动拆简拼:"北京大学" → "bjdx"。算不出 → None。
pub(crate) fn auto_code(word: &str) -> Option<String> {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return None; };
    let f = dll.auto_code?;
    let w = CString::new(word).ok()?;
    let ptr = unsafe { f(h, w.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    if s.is_empty() { None } else { Some(s) }
}

/// 引擎按词反查全拼:"北京大学" → "beijingdaxue"(无空格)。算不出 → None。
pub(crate) fn word_pinyin(word: &str) -> Option<String> {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return None; };
    let f = dll.word_pinyin?;
    let w = CString::new(word).ok()?;
    let ptr = unsafe { f(h, w.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    let s = s.replace(' ', "");
    if s.is_empty() { None } else { Some(s) }
}

/// 造一条手工词:编码优先用调用方给的,其次引擎全拼,最后引擎简拼。
///
/// 为什么优先**全拼**当主 key:手写词的 `key` 是查询主键,简拼只做别名行;
/// 主行放全拼,`yakebicaixiang` / `ykbcx` / `yakebicx` 才能都命中(2026-11-25
/// 测试机反馈:只写简拼时全拼打不出来)。纯英文词条没有拼音,直接用原文小写当编码。
///
/// 返回实际使用的编码;词条为空或编码完全推不出来 → Err(调用方据此提示用户手填)。
pub fn add_word_auto(word: &str, pinyin: Option<&str>, pos: i64) -> Result<String, String> {
    let word = word.trim();
    if word.is_empty() {
        return Err("词条为空".to_string());
    }
    if word.chars().count() > 30 {
        return Err("词条太长(>30 字),像是一段话而不是词条".to_string());
    }
    let given = pinyin.map(|s| s.trim().replace(' ', "")).filter(|s| !s.is_empty());
    let code = match given {
        Some(g) => g,
        None => word_pinyin(word).or_else(|| auto_code(word)).unwrap_or_else(|| {
            if word.is_ascii() {
                word.to_ascii_lowercase()
            } else {
                String::new()
            }
        }),
    };
    if code.is_empty() {
        return Err(format!("算不出「{word}」的编码,请用 --pinyin 指定"));
    }
    if !user_dict_add_pos(&code, word, pos) {
        return Err("写入词库失败(引擎未加载或词库不可写)".to_string());
    }
    Ok(code)
}

// ── 黑/白名单(2026-11-17)──────────────────────────────────────────────────
// 界面语义:
//   「屏蔽」→ 黑名单:该词彻底不出现在候选(引擎 apply_blacklist_whitelist 直接剔除)
//   「置顶」→ 白名单:候选加权 +WHITELIST_BONUS(10M),等于永久排前面
//   「解除」→ 从黑白名单都移除,回到普通词

/// 读名单 JSON。返回 None 表示引擎 DLL 不支持(旧版)。
pub(crate) fn list_json(is_black: bool) -> Option<String> {
    let dll = load_ime_dll().ok()?;
    let h = mgmt_engine()?;
    let f = if is_black { dll.blacklist_get? } else { dll.whitelist_get? };
    let ptr = unsafe { f(h) };
    if ptr.is_null() {
        return Some("[]".to_string());
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    Some(s)
}

/// 加入黑名单(屏蔽)。reason 只是备注,进 db 便于回溯。
pub(crate) fn blacklist_add(word: &str, reason: &str) -> bool {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return false; };
    let (Some(f), Ok(w), Ok(r)) = (dll.blacklist_add, CString::new(word), CString::new(reason)) else {
        return false;
    };
    unsafe { f(h, w.as_ptr(), r.as_ptr()) == 1 }
}

/// 移出黑名单,返回删除行数。
pub(crate) fn blacklist_remove(word: &str) -> i32 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let (Some(f), Ok(w)) = (dll.blacklist_remove, CString::new(word)) else { return 0; };
    unsafe { f(h, w.as_ptr()) }
}

/// 加入白名单(置顶)。
pub(crate) fn whitelist_add(word: &str, reason: &str) -> bool {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return false; };
    let (Some(f), Ok(w), Ok(r)) = (dll.whitelist_add, CString::new(word), CString::new(reason)) else {
        return false;
    };
    unsafe { f(h, w.as_ptr(), r.as_ptr()) == 1 }
}

/// 移出白名单,返回删除行数。
pub(crate) fn whitelist_remove(word: &str) -> i32 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let (Some(f), Ok(w)) = (dll.whitelist_remove, CString::new(word)) else { return 0; };
    unsafe { f(h, w.as_ptr()) }
}

/// 名单是否可用(旧引擎 DLL 缺导出时 UI 置灰)。
pub(crate) fn list_available() -> bool {
    matches!(load_ime_dll(), Ok(dll) if dll.blacklist_add.is_some() && dll.whitelist_get.is_some())
        && mgmt_engine().is_some()
}

/// 搜索主词库(JSON 数组字符串)。不可用/失败 → None。
pub(crate) fn dict_search_json(term: &str) -> Option<String> {
    let dll = load_ime_dll().ok()?;
    let h = mgmt_engine()?;
    let f = dll.dict_search?;
    let t = CString::new(term).ok()?;
    let ptr = unsafe { f(h, t.as_ptr()) };
    if ptr.is_null() {
        return Some("[]".to_string());
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    Some(s)
}

/// 分页搜索主词库(JSON 数组)。不可用 → None。
pub(crate) fn dict_search_page_json(term: &str, limit: i32, offset: i32) -> Option<String> {
    let dll = load_ime_dll().ok()?;
    let h = mgmt_engine()?;
    let f = dll.dict_search_page?;
    let t = CString::new(term).ok()?;
    let ptr = unsafe { f(h, t.as_ptr(), limit, offset) };
    if ptr.is_null() {
        return Some("[]".to_string());
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { (dll.free_string)(ptr) };
    Some(s)
}

/// 主库匹配总条数。不可用 → 0。
pub(crate) fn dict_count(term: &str) -> i64 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let Some(f) = dll.dict_count else { return 0; };
    let Ok(t) = CString::new(term) else { return 0; };
    unsafe { f(h, t.as_ptr()) }
}

// ============================================================
// 主库可写 crate 内 API(2026-09-04,词库管理「全部词库」tab 删/加/改用)
// ============================================================

/// 主库删除词条。返回删除行数(0=不可用/不存在/失败)。
pub(crate) fn main_dict_delete(pinyin: &str, word: &str) -> i32 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let Some(f) = dll.main_delete else { return 0; };
    let (Ok(p), Ok(w)) = (CString::new(pinyin), CString::new(word)) else { return 0; };
    unsafe { f(h, p.as_ptr(), w.as_ptr()) }
}

/// 主库 upsert 词条(加词/改权重)。成功 → true。
pub(crate) fn main_dict_upsert(pinyin: &str, word: &str, weight: i64) -> bool {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return false; };
    let Some(f) = dll.main_upsert else { return false; };
    let (Ok(p), Ok(w)) = (CString::new(pinyin), CString::new(word)) else { return false; };
    unsafe { f(h, p.as_ptr(), w.as_ptr(), weight) == 1 }
}

/// 同 key 主库 phrase 最高词频(改权重参考)。不可用 → 0。
pub(crate) fn main_dict_max_weight(pinyin: &str) -> i64 {
    let (Ok(dll), Some(h)) = (load_ime_dll(), mgmt_engine()) else { return 0; };
    let Some(f) = dll.main_max_weight else { return 0; };
    let Ok(p) = CString::new(pinyin) else { return 0; };
    unsafe { f(h, p.as_ptr()) }
}

/// 主库可写是否可用(引擎带 main_* 导出)。
pub(crate) fn main_dict_writable() -> bool {
    match (load_ime_dll(), mgmt_engine()) {
        (Ok(dll), Some(_)) => dll.main_delete.is_some() && dll.main_upsert.is_some(),
        _ => false,
    }
}

/// T2 阶段用作最小烟囱的 echo — T3 阶段保留作 ABI smoke。
/// 注:本函数返回的指针由本 crate 的 `prisir_tsf_free_string` 释放。
#[no_mangle]
pub extern "C" fn prisir_tsf_echo(input: *const c_char) -> *mut c_char {
    if input.is_null() { return std::ptr::null_mut(); }
    let cstr = unsafe { CStr::from_ptr(input) };
    let s = cstr.to_string_lossy().into_owned();
    match CString::new(s) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

// ============================================================
// Rust-side helper — ipc.rs + 未来 chrome UI 调
// ============================================================

/// 返回 `prisir_tsf_version()` 的 `String`(自动 *copy* 进 std 字符串)。
///
/// ipc.rs 的 `version` method 调它给 chrome settings UI 显示;不走 dll,不需要 LoadLibrary。
pub fn prisir_tsf_version_string() -> String {
    let cstr = unsafe { CStr::from_ptr(prisir_tsf_version()) };
    cstr.to_string_lossy().into_owned()
}

// ============================================================
// 测试辅助 — 给 tests/tsf_smoke.rs 用 #[ignore] smoke
// ============================================================

/// 返回 DLL 路径查找结果(只跑路径解析,不实际 LoadLibrary)。
/// 给 smoke test 用来断言路径优先级正确,不需要真实 dll 存在。
pub fn locate_dll_path_for_test() -> String {
    locate_ime_dll_path()
}