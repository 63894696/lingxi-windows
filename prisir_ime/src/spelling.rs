//! 编码层与词典层解耦(2026-12-05,借鉴紫光双拼 / Rime Spelling Algebra)。
//!
//! 核心思想(来自 `waveform/ziguang_shuangpin`):
//!   - 双拼、全拼、方言拼音只是**同一份全拼词库的不同"输入编码"**。
//!   - 紫光双拼用 `speller.algebra` 的声明式规则把双拼键码写成全拼,词典始终是 luna_pinyin,
//!     用户自造词也以全拼存储、跨方案共享。
//!   - 收益:加一种编码方案只动"编码→检索码"这一层,不碰词库、不碰上屏链路。
//!
//! 灵犀现状:主库 `pinyin(key=全拼)` + `phrase` 共用;用户词 user_word 已以全拼主行存储
//! (`alias` 列存简拼/自定义码)。**解耦已完成大半**,本模块补上缺失的一环:
//! 在 query 之前,把输入编码经一个可插拔变换层翻译成全拼检索码。
//!
//! 设计约束:
//!   - 默认 `Identity`(原样),不开启时对热路径零影响 —— 现有拼音/五笔行为完全不变。
//!   - 变换是**纯函数表驱动**,不引入 Rime 的完整 DSL(避免重复建设、保持可单测)。
//!   - 只映射"编码→检索码";候选生成、排序、上屏全部复用现有链路。

use std::collections::HashMap;

/// 编码方案:把用户的输入编码翻译成词库检索用的全拼。
#[derive(Debug, Clone)]
pub enum SpellingScheme {
    /// 原样输出(默认)。拼音/五笔走既有路径,不经变换。
    Identity,
    /// 表驱动的双拼:每个"声母键 + 韵母键"二元组 → 一个全拼音节。
    /// 映射表由方案提供(如紫光双拼),本引擎只负责应用。
    DoublePinyin {
        name: String,
        /// key = 两字符编码(如 "ba" → "ba"),value = 全拼音节。
        map: HashMap<String, String>,
    },
}

impl Default for SpellingScheme {
    fn default() -> Self {
        SpellingScheme::Identity
    }
}

impl SpellingScheme {
    pub fn identity() -> Self {
        SpellingScheme::Identity
    }

    /// 构造一个双拼方案。`pairs` 每一项是 (双拼编码, 对应全拼),如 ("vh", "zhong")。
    pub fn double_pinyin(name: impl Into<String>, pairs: &[(&str, &str)]) -> Self {
        SpellingScheme::DoublePinyin {
            name: name.into(),
            map: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            SpellingScheme::Identity => "identity",
            SpellingScheme::DoublePinyin { name, .. } => name,
        }
    }

    pub fn is_identity(&self) -> bool {
        matches!(self, SpellingScheme::Identity)
    }

    /// 把输入编码翻译成全拼检索码。
    ///
    /// 双拼方案按**两字符一组**切分查表:命中则替换为全拼音节,未命中的字符原样保留
    /// (这样简拼/混拼不会因个别键不在表里而整串失效)。Identity 直接原样返回。
    pub fn encode(&self, input: &str) -> String {
        let SpellingScheme::DoublePinyin { map, .. } = self else {
            return input.to_string();
        };
        let chars: Vec<char> = input.chars().collect();
        let mut out = String::with_capacity(input.len() * 2);
        let mut i = 0;
        while i < chars.len() {
            if i + 1 < chars.len() {
                let key: String = [chars[i], chars[i + 1]].iter().collect();
                if let Some(syllable) = map.get(&key) {
                    out.push_str(syllable);
                    i += 2;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_noop() {
        let s = SpellingScheme::identity();
        assert_eq!(s.encode("nihao"), "nihao");
        assert_eq!(s.encode("wabj"), "wabj");
        assert!(s.is_identity());
    }

    #[test]
    fn double_pinyin_maps_pairs() {
        // 示例:紫光双拼 "vh" = zhong,"bk" = hao(仅为演示映射,非完整键位表)。
        let s = SpellingScheme::double_pinyin(
            "ziguang-demo",
            &[("vh", "zhong"), ("bk", "hao")],
        );
        assert_eq!(s.encode("vhbk"), "zhonghao");
        assert_eq!(s.name(), "ziguang-demo");
        assert!(!s.is_identity());
    }

    #[test]
    fn unmatched_chars_pass_through() {
        // 个别键不在表里不应让整串失效(简拼/混拼兼容)。
        let s = SpellingScheme::double_pinyin("demo", &[("vh", "zhong")]);
        assert_eq!(s.encode("vhx"), "zhongx");
    }

    #[test]
    fn partial_pair_does_not_crash() {
        let s = SpellingScheme::double_pinyin("demo", &[("vh", "zhong")]);
        assert_eq!(s.encode("v"), "v");
        assert_eq!(s.encode(""), "");
    }
}
