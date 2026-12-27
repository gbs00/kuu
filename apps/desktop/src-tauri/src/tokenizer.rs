use jieba_rs::Jieba;
use std::sync::OnceLock;

static JIEBA: OnceLock<Jieba> = OnceLock::new();

fn jieba() -> &'static Jieba {
    JIEBA.get_or_init(Jieba::new)
}

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
        || ('\u{3400}'..='\u{4dbf}').contains(&c)
        || ('\u{f900}'..='\u{faff}').contains(&c)
}

fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || is_cjk(c)
}

/// Shared tokenization used on BOTH FTS5 write and query paths so CJK + Latin queries match deterministically.
pub fn tokenize_for_fts(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in jieba().cut_for_search(text, true) {
        let cleaned: String = raw
            .chars()
            .filter(|c| is_token_char(*c))
            .flat_map(|c| c.to_lowercase())
            .collect();
        if !cleaned.is_empty() {
            tokens.push(cleaned);
        }
    }
    tokens
}

pub fn tokenize_to_index_string(text: &str) -> String {
    tokenize_for_fts(text).join(" ")
}

/// Builds a safe FTS5 MATCH query string using the exact same jieba tokenizer.
/// Quotes each token to eliminate FTS5 syntax injection (OR / NOT / * / unmatched quotes).
pub fn build_fts_match_query(raw_query: &str) -> Option<String> {
    let mut tokens = tokenize_for_fts(raw_query);
    tokens.dedup();
    if tokens.is_empty() {
        return None;
    }
    let expr = tokens
        .into_iter()
        .take(12)
        .map(|tok| format!("\"{}\"", tok.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" AND ");
    Some(expr)
}

/// Escapes `%`, `_`, and `\` for safe parameterized SQLite `LIKE ... ESCAPE '\'` fallback.
pub fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('%');
    for ch in raw.trim().chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out.push('%');
    out
}

/// Returns true for 1-char CJK queries where substring matching catches characters inside compound words.
/// 2+ char words (both CJK like "邸报" and Latin like "AI"/"Go") use FTS5 first and only fall back if FTS returns 0 hits.
pub fn needs_single_cjk_substring_fallback(raw: &str) -> bool {
    let trimmed = raw.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    chars.len() == 1 && is_cjk(chars[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_query_tokenization_match_for_chinese_and_english() {
        let indexed = tokenize_to_index_string("本地优先的 Tauri 2 阅读器与高亮笔记");
        assert!(indexed.contains("本地"));
        assert!(indexed.contains("高亮"));
        assert!(indexed.contains("tauri"));

        let q = build_fts_match_query("高亮 Tauri").unwrap();
        assert_eq!(q, "\"高亮\" AND \"tauri\"");
    }

    #[test]
    fn neutralizes_fts_syntax_injection() {
        let q = build_fts_match_query("foo\" OR 1=1 *** ---").unwrap();
        assert!(!q.contains("***"));
        assert!(q.contains("\"foo\""));
    }

    #[test]
    fn escapes_like_wildcards_and_scopes_short_fallback() {
        assert_eq!(escape_like_pattern("100%_test\\x"), "%100\\%\\_test\\\\x%");
        assert!(needs_single_cjk_substring_fallback("空"));
        assert!(!needs_single_cjk_substring_fallback("AI"));
        assert!(!needs_single_cjk_substring_fallback("邸报"));
    }
}
