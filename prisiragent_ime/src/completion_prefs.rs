//! R1 词级重排 / R2 短语联想 开关配置持久化（2026-12-05）
//!
//! 背景：R1 强度（0关/1弱/2强）与 R2 三元开关此前只在引擎内 AtomicU8 可调，
//! 重启回默认——违反方案第八节「关掉必须真的关掉，不因升级回滚」的红线。
//! 本模块把开关落到 `%LOCALAPPDATA%\Prisir\IME\completion_prefs.json`，
//! 与 open_api.json / quick_add_hotkey.json 同目录，复用同一套容错范式。
//!
//! 读取发生在引擎进程级 OnceLock 后台建好之后（tsf_input_processor::
//! engine_handle_async），写入发生在 CLI `--completion-config`。IPC/open_api
//! 是独立进程拿不到 TSF 的 engine handle，故采用「写盘 + 启动恢复」语义，
//! 与简繁偏好 script_pref 完全一致；用户改完开关，下次输入法进程启动即生效。
//!
//! 字段全部逐项容错：缺失/损坏/越界 → 单项回退默认，不让一份手改坏 JSON
//! 把整个补全功能关掉或写进非法值。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// R1 强度默认 = 关（0）；引擎侧 RerankStrength::Off 同值。
/// 2026-12-06 由 1(弱) 改 0(关)：实测弱档只在"相邻权重精确相等"时才动作，真实
/// 词库几乎不成立 → 等于没开；强档只要 1 次 bigram 就能顶过上百倍权重差 → 太激进。
/// 词频前移改由个人词频闭环按频次渐进完成(见引擎 FREQ_STEP/PIN_THRESHOLD)。
pub const DEFAULT_RERANK_STRENGTH: i32 = 0;
/// R2 默认开；引擎侧 phrase_enabled 初值 1。
pub const DEFAULT_PHRASE_ENABLED: bool = true;
/// R2 默认最多 3 条；引擎侧 phrase_max_candidates 初值 3。
pub const DEFAULT_PHRASE_MAX_CANDIDATES: i32 = 3;
/// R2 默认连续 2 次；引擎侧 phrase_max_iterations 初值 2。
pub const DEFAULT_PHRASE_MAX_ITERATIONS: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionPrefs {
    /// R1 重排强度：0=关、1=弱（同权重档破平局）、2=强（最多前移3位）。
    pub rerank_strength: i32,
    /// R2 短语联想总开关。
    pub phrase_enabled: bool,
    /// R2 每次最多推几条短语，合法区间 1-3。
    pub phrase_max_candidates: i32,
    /// R2 最多连续联想几次，0=不限。
    pub phrase_max_iterations: i32,
}

impl Default for CompletionPrefs {
    fn default() -> Self {
        Self {
            rerank_strength: DEFAULT_RERANK_STRENGTH,
            phrase_enabled: DEFAULT_PHRASE_ENABLED,
            phrase_max_candidates: DEFAULT_PHRASE_MAX_CANDIDATES,
            phrase_max_iterations: DEFAULT_PHRASE_MAX_ITERATIONS,
        }
    }
}

/// `%LOCALAPPDATA%\Prisir\IME\completion_prefs.json`；无 LOCALAPPDATA 时退 C:\Temp\Prisir\IME\。
/// 与 open_api::config_path / hotkey::quick_add_config_path 同目录。
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Temp"));
    base.join("Prisir")
        .join("IME")
        .join("completion_prefs.json")
}

/// 归一化到合法区间：强度 0-2，条数 1-3，连续次数 0-100（0=不限）。
/// 手改 JSON 写进越界值不会让引擎拿到非法参数。
pub fn normalize(mut p: CompletionPrefs) -> CompletionPrefs {
    p.rerank_strength = p.rerank_strength.clamp(0, 2);
    p.phrase_max_candidates = p.phrase_max_candidates.clamp(1, 3);
    p.phrase_max_iterations = p.phrase_max_iterations.clamp(0, 100);
    p
}

fn read_file() -> Option<CompletionPrefs> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    // 逐字段容错：任一项缺失/类型不对，只回退那一项，其余照旧。
    let d = CompletionPrefs::default();
    Some(normalize(CompletionPrefs {
        rerank_strength: v
            .get("rerank_strength")
            .and_then(|x| x.as_i64())
            .map(|x| x as i32)
            .unwrap_or(d.rerank_strength),
        phrase_enabled: v
            .get("phrase_enabled")
            .and_then(|x| x.as_bool())
            .unwrap_or(d.phrase_enabled),
        phrase_max_candidates: v
            .get("phrase_max_candidates")
            .and_then(|x| x.as_i64())
            .map(|x| x as i32)
            .unwrap_or(d.phrase_max_candidates),
        phrase_max_iterations: v
            .get("phrase_max_iterations")
            .and_then(|x| x.as_i64())
            .map(|x| x as i32)
            .unwrap_or(d.phrase_max_iterations),
    }))
}

/// 读当前配置。文件缺失/损坏 → 引擎默认值（弱/开/3/2）。
pub fn load_config() -> CompletionPrefs {
    read_file().unwrap_or_default()
}

/// 把一份配置应用到引擎（幂等，走 AtomicU8 store）。
/// `handle` 空或旧 DLL 缺导出时静默无效，不影响基础打字。
pub fn apply_all(handle: *mut std::ffi::c_void, p: &CompletionPrefs) {
    if handle.is_null() {
        return;
    }
    let _ = crate::ffi::tsf_set_rerank_strength(handle, p.rerank_strength);
    let _ = crate::ffi::tsf_set_phrase_config(
        handle,
        if p.phrase_enabled { 1 } else { 0 },
        p.phrase_max_candidates,
        p.phrase_max_iterations,
    );
}

/// 热路径同步：1 秒 TTL 缓存，仅在配置变化时 apply。
/// CLI 写盘后，下一次按键查询（TTL 到期）即生效——「关掉必须真的关掉」不需要重启。
/// 与 `hotkey::load_quick_add` 同范式；TTL 内只一次 Mutex 锁，不读盘。
pub fn sync_to_engine(handle: *mut std::ffi::c_void) {
    if handle.is_null() {
        return;
    }
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static CACHE: OnceLock<Mutex<(Instant, CompletionPrefs)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        Mutex::new((Instant::now() - Duration::from_secs(5), CompletionPrefs::default()))
    });
    let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
    if g.0.elapsed() < Duration::from_secs(1) {
        return;
    }
    let fresh = load_config();
    if fresh != g.1 {
        apply_all(handle, &fresh);
        *g = (Instant::now(), fresh);
    } else {
        g.0 = Instant::now();
    }
}

/// 落盘。归一化后写入，保证磁盘上永远是合法值。
pub fn save_config(p: &CompletionPrefs) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let p = normalize(*p);
    let text = serde_json::json!({
        "rerank_strength": p.rerank_strength,
        "phrase_enabled": p.phrase_enabled,
        "phrase_max_candidates": p.phrase_max_candidates,
        "phrase_max_iterations": p.phrase_max_iterations,
        "_note": "R1词级重排强度(0关/1弱/2强) + R2短语联想开关。改完1秒内下一次按键生效；重启不回滚；关掉必须真关。",
    });
    std::fs::write(&path, serde_json::to_string_pretty(&text).map_err(|e| e.to_string())?)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matches_engine() {
        let d = CompletionPrefs::default();
        // 2026-12-06:默认强度由 1(弱) 改为 0(关),与引擎 RerankStrength::Off 对齐。
        assert_eq!(d.rerank_strength, 0);
        assert!(d.phrase_enabled);
        assert_eq!(d.phrase_max_candidates, 3);
        assert_eq!(d.phrase_max_iterations, 2);
    }

    #[test]
    fn normalize_clamps_all_fields() {
        let p = normalize(CompletionPrefs {
            rerank_strength: 99,
            phrase_enabled: false,
            phrase_max_candidates: -5,
            phrase_max_iterations: 1000,
        });
        assert_eq!(p.rerank_strength, 2);
        assert!(!p.phrase_enabled);
        assert_eq!(p.phrase_max_candidates, 1);
        assert_eq!(p.phrase_max_iterations, 100);

        let p = normalize(CompletionPrefs {
            rerank_strength: -9,
            phrase_enabled: true,
            phrase_max_candidates: 99,
            phrase_max_iterations: -1,
        });
        assert_eq!(p.rerank_strength, 0);
        assert_eq!(p.phrase_max_candidates, 3);
        assert_eq!(p.phrase_max_iterations, 0);
    }

    #[test]
    fn config_path_uses_localappdata() {
        let p = config_path();
        assert!(p.ends_with("Prisir/IME/completion_prefs.json")
            || p.ends_with(r"Prisir\IME\completion_prefs.json"));
    }
}
