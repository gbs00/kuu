use url::Url;

/// Only strictly unambiguous ad/share tracking parameters are stripped globally.
/// Meaningful params like `version`, `from`, `ref` are preserved outside WeChat.
const GLOBAL_TRACKING_PARAMS: &[&str] = &[
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "utm_id",
    "spm",
    "isappinstalled",
    "fbclid",
    "gclid",
    "msclkid",
    "mc_cid",
    "mc_eid",
    "vd_source",
    "share_token",
    "share_source",
    "share_from",
];

const WECHAT_ESSENTIAL: &[&str] = &["__biz", "mid", "idx", "sn"];

fn is_spa_hash_route(fragment: &str) -> bool {
    fragment.starts_with('/') || fragment.starts_with("!/")
}

/// Internal manual notes own the entire legacy host. Check the parsed host,
/// independent of path spelling, tracking query, fragment or credentials.
pub(crate) fn is_internal_source(url: &Url) -> bool {
    url.scheme() == "kuu-local"
        || url.host_str().is_some_and(|host| {
            host.trim_end_matches('.')
                .eq_ignore_ascii_case("notes.kuu.local")
        })
}

pub fn canonicalize_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    if trimmed.len() > 4096 {
        return Err("URL exceeds maximum length of 4096 characters".to_string());
    }

    let mut parsed = Url::parse(trimmed).map_err(|e| format!("Invalid URL: {e}"))?;
    if is_internal_source(&parsed) {
        return Err("内部剪存地址不能用作外部来源".into());
    }
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => return Err(format!("Unsupported URL scheme: {scheme}")),
    }

    if parsed.host_str().is_none() {
        return Err("URL must contain a host".to_string());
    }

    // Preserve SPA hash routes (#/... or #!/...), strip ordinary section anchors (#section-1, #rd)
    let keep_fragment = parsed
        .fragment()
        .map(is_spa_hash_route)
        .unwrap_or(false);
    if !keep_fragment {
        parsed.set_fragment(None);
    }

    let host_lower = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let is_wechat = host_lower == "mp.weixin.qq.com" && parsed.path().starts_with("/s");

    let mut kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter_map(|(k, v)| {
            let ks = k.into_owned();
            let vs = v.into_owned();
            let kl = ks.to_ascii_lowercase();
            if is_wechat {
                if WECHAT_ESSENTIAL.contains(&ks.as_str()) {
                    Some((ks, vs))
                } else {
                    None
                }
            } else if GLOBAL_TRACKING_PARAMS.contains(&kl.as_str()) || kl.starts_with("utm_") {
                None
            } else {
                Some((ks, vs))
            }
        })
        .collect();

    kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept {
            ser.append_pair(&k, &v);
        }
    }

    let path = parsed.path().to_string();
    if path.len() > 1 && path.ends_with('/') {
        let trimmed_path = path.trim_end_matches('/');
        parsed.set_path(if trimmed_path.is_empty() { "/" } else { trimmed_path });
    }

    Ok(parsed.to_string())
}

pub fn estimate_reading_stats(markdown: &str) -> (i64, i64) {
    let mut cjk: i64 = 0;
    let mut latin_words: i64 = 0;
    let mut in_word = false;

    for ch in markdown.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch)
            || ('\u{3400}'..='\u{4dbf}').contains(&ch)
            || ('\u{f900}'..='\u{faff}').contains(&ch)
        {
            cjk += 1;
            in_word = false;
        } else if ch.is_ascii_alphanumeric() {
            if !in_word {
                latin_words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }

    let total = cjk + latin_words;
    let mins = ((cjk as f64 / 380.0) + (latin_words as f64 / 220.0))
        .round()
        .max(1.0) as i64;
    (total, mins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_wechat_and_preserves_meaningful_params_and_spa_routes() {
        let u = canonicalize_url(
            "https://mp.weixin.qq.com/s?__biz=MzA1&mid=2650&idx=1&sn=abcd&chksm=123&scene=21#rd",
        )
        .unwrap();
        assert_eq!(
            u,
            "https://mp.weixin.qq.com/s?__biz=MzA1&idx=1&mid=2650&sn=abcd"
        );

        let u2 = canonicalize_url(
            "https://Example.COM/post/zen/?utm_source=x&version=2&b=2&a=1&fbclid=9#top",
        )
        .unwrap();
        assert_eq!(u2, "https://example.com/post/zen?a=1&b=2&version=2");

        let spa = canonicalize_url("https://docs.example.com/app/#/guide/v2").unwrap();
        assert_eq!(spa, "https://docs.example.com/app#/guide/v2");
    }

    #[test]
    fn rejects_dangerous_schemes() {
        assert!(canonicalize_url("javascript:alert(1)").is_err());
        assert!(canonicalize_url("file:///etc/passwd").is_err());
        assert!(canonicalize_url("data:text/html,hi").is_err());
    }
}
