//! Snapshot authorization and physical verification are deliberately separate.
use super::*;
use crate::media::*;
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::io::Read;

pub(super) const INVALID: &str =
    "InlineReferenceUnverified: 这篇文章的部分内嵌图片无法核实，未生成完整导出或备份";

// Fail closed on parse errors: not recognizing an inline hostname never
// constitutes proof of a remote candidate.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Inline,
    Remote,
}

pub(super) fn source(url: &str, mapped: Option<&str>) -> Result<Source, &'static str> {
    if let Some(sha) = url.strip_prefix("https://kuu-inline.invalid/sha256/") {
        return (is_valid_sha256_hex(sha) && mapped == Some(sha))
            .then_some(Source::Inline)
            .ok_or(INVALID);
    }
    is_remote_image_candidate(url)
        .then_some(Source::Remote)
        .ok_or(INVALID)
}

pub(super) struct Refs {
    pub order: Vec<(i64, String)>,
    pub mappings: Vec<(String, String)>,
    pub inline: Vec<String>,
}

pub(super) fn refs(c: &Connection, id: &str, rev: i64, body: &str) -> Result<Refs> {
    let order = c
        .prepare_cached("SELECT position,original_url FROM article_media_order WHERE article_id=? AND content_revision=? ORDER BY position")?
        .query_map(params![id, rev], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mappings = c
        .prepare_cached(
            "SELECT original_url,sha256 FROM article_media WHERE article_id=? ORDER BY rowid",
        )?
        .query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut known = HashMap::new();
    for (url, sha) in &mappings {
        if source(url, Some(sha)).map_err(anyhow::Error::msg)? == Source::Inline {
            known.insert(url.as_str(), sha);
        }
    }
    let mut targets = Vec::new();
    if order.is_empty() {
        if !known.is_empty()
            || body
                .as_bytes()
                .windows(18)
                .any(|s| s.eq_ignore_ascii_case(b"kuu-inline.invalid"))
        {
            targets = legacy(body)?;
        }
    } else {
        for (pos, url) in &order {
            ensure!(*pos >= 0, INVALID);
            let mapped = known.get(url.as_str()).map(|s| s.as_str());
            if source(url, mapped).map_err(anyhow::Error::msg)? == Source::Inline {
                targets.push(url.as_str())
            }
        }
    }
    let mut inline = Vec::new();
    let mut seen = HashSet::new();
    for url in targets {
        let hash = known.get(url).ok_or_else(|| anyhow::anyhow!(INVALID))?;
        if seen.insert(url) {
            inline.push((*hash).clone())
        }
    }
    ensure!(known.len() == seen.len(), INVALID);
    Ok(Refs {
        order,
        mappings,
        inline,
    })
}

/// Called under the final IMMEDIATE transaction. Existing holds survive even if
/// the same content returns later. A retained current mapping needs no new hold.
pub(super) fn hold_replaced(
    c: &Connection,
    id: &str,
    rev: i64,
    pinned: bool,
    next: &[CachedMedia],
) -> std::result::Result<(), String> {
    // Validate before replacing any association. Use the verdict from this
    // transaction instead of a second, less strict SQL prefix match.
    let has_inline = schema::verify_media(c, Some(id))?;
    let mut lost = HashSet::new();
    if has_inline {
        let body: String = c
            .query_row(
                "SELECT content_markdown FROM articles WHERE id=?",
                [id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        lost.extend(refs(c, id, rev, &body).map_err(|e| e.to_string())?.inline);
    }
    if pinned {
        let mut stmt = c
            .prepare(
                "SELECT sha256 FROM article_media WHERE article_id=?1
            UNION SELECT lead_image_hash FROM articles WHERE id=?1 AND lead_image_hash IS NOT NULL",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([id], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows {
            lost.insert(row.map_err(|e| e.to_string())?);
        }
    }
    for image in next {
        lost.remove(&image.sha256);
    }
    for sha in lost {
        c.execute(
            "INSERT OR IGNORE INTO article_media_holds(article_id,sha256) VALUES(?,?)",
            params![id, sha],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn destination(line: &str, mut i: usize) -> Result<(&str, usize)> {
    let b = line.as_bytes();
    let url = if b.get(i) == Some(&b'<') {
        i += 1;
        let start = i;
        loop {
            match b.get(i) {
                Some(b'>') => break,
                Some(b'\\') => i += 2,
                None | Some(b'<') => anyhow::bail!(INVALID),
                _ => i += 1,
            }
        }
        i += 1;
        &line[start..i - 1]
    } else {
        let start = i;
        let mut depth = 0usize;
        while let Some(&ch) = b.get(i) {
            match ch {
                b'\\' => {
                    i += 2;
                    continue;
                }
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                b' ' | b'\t' => break,
                _ => (),
            }
            i += 1;
        }
        ensure!(depth == 0 && i <= b.len(), INVALID);
        &line[start..i]
    };
    Ok((url, i))
}

// Consume a complete inline link in one pass. No title or destination bytes
// are subsequently examined as Markdown. Reject multiline/ambiguous tails.
fn link_tail(line: &str, mut i: usize) -> Result<(&str, usize)> {
    let b = line.as_bytes();
    let spaces = |i: &mut usize| {
        while matches!(b.get(*i), Some(b' ' | b'\t')) {
            *i += 1;
        }
    };
    spaces(&mut i);
    let (url, end) = destination(line, i)?;
    i = end;
    spaces(&mut i);
    if b.get(i) != Some(&b')') {
        ensure!(i > end, INVALID);
        let close = match b.get(i) {
            Some(b'"') => b'"',
            Some(b'\'') => b'\'',
            Some(b'(') => b')',
            _ => anyhow::bail!(INVALID),
        };
        i += 1;
        loop {
            match b.get(i) {
                Some(ch) if *ch == close => break,
                Some(b'\\') => i += 2,
                Some(b'(') if close == b')' => anyhow::bail!(INVALID),
                None => anyhow::bail!(INVALID),
                _ => i += 1,
            }
        }
        i += 1;
        spaces(&mut i);
    }
    ensure!(b.get(i) == Some(&b')'), INVALID);
    Ok((url, i + 1))
}

// URI/email autolinks are opaque text. Do not scan their contents for images.
fn autolink_len(line: &str) -> Result<usize> {
    let end = line.find('>').ok_or_else(|| anyhow::anyhow!(INVALID))?;
    let inner = &line[1..end];
    ensure!(
        !inner.bytes().any(|c| c <= b' ' || c == b'<' || c == 127),
        INVALID
    );
    let uri = inner.split_once(':').is_some_and(|(scheme, _)| {
        (2..=32).contains(&scheme.len())
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c))
    });
    let email = inner.split_once('@').is_some_and(|(name, domain)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_\x60{|}~-".contains(&c))
            && domain.split('.').all(|part| {
                (1..=63).contains(&part.len())
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
    });
    ensure!(uri || email, INVALID);
    Ok(end + 1)
}

enum Definition {
    Destination,
    OptionalTitle,
    Title(u8),
}

// After peeling block containers, consume the entire definition. A title
// may start on the following line and span several nonblank lines.
fn skip_definition(line: &str, state: &mut Option<Definition>) -> Result<bool> {
    use Definition::*;
    let quoted = |s: &str| matches!(s.as_bytes().first(), Some(b'"' | b'\'' | b'('));
    if matches!(state, Some(OptionalTitle)) && !quoted(line) {
        *state = None;
    }
    let mut rest = line;
    if state.is_none() {
        if !line.starts_with('[') {
            return Ok(false);
        }
        let b = line.as_bytes();
        let mut i = 1;
        while i < b.len() && b[i] != b']' {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        if b.get(i + 1) != Some(&b':') {
            return Ok(false);
        }
        ensure!(!line[1..i].trim().is_empty(), INVALID);
        rest = line[i + 2..].trim_start_matches([' ', '\t']);
        *state = Some(Destination);
    }
    ensure!(
        !line.is_empty() && !line.to_ascii_lowercase().contains(KUU_INLINE_MEDIA_HOST),
        INVALID
    );
    if matches!(state, Some(Destination)) {
        if rest.is_empty() {
            return Ok(true);
        }
        let (_, end) = destination(rest, 0)?;
        ensure!(end > 0, INVALID);
        rest = &rest[end..];
        ensure!(rest.is_empty() || rest.starts_with([' ', '\t']), INVALID);
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            *state = Some(OptionalTitle);
            return Ok(true);
        }
    }
    let close = if let Some(Title(close)) = state {
        *close
    } else {
        ensure!(quoted(rest), INVALID);
        let ch = rest.as_bytes()[0];
        rest = &rest[1..];
        if ch == b'(' {
            b')'
        } else {
            ch
        }
    };
    let mut escaped = false;
    for (i, ch) in rest.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if ch == b'\\' {
            escaped = true;
        } else if ch == close {
            ensure!(rest[i + 1..].trim_matches([' ', '\t']).is_empty(), INVALID);
            *state = None;
            return Ok(true);
        } else {
            ensure!(close != b')' || ch != b'(', INVALID);
        }
    }
    ensure!(!escaped, INVALID);
    *state = Some(Title(close));
    Ok(true)
}

// Legacy parsing only narrows an existing mapping set. Never open a path from text.
fn legacy(body: &str) -> Result<Vec<&str>> {
    let mut result = Vec::new();
    let mut fence = None;
    let mut ticks = 0;
    let mut comment = false;
    let mut definition = None;
    for raw in body.lines() {
        // A fence can only close in the same block quote context. List
        // continuations use the content column, not a second list marker.
        let mut line = raw;
        let (mut col, mut quotes, mut base, mut list) = (0usize, 0usize, 0usize, false);
        loop {
            let before = col;
            while let Some(&ch) = line.as_bytes().first() {
                match ch {
                    b' ' => col += 1,
                    b'\t' => col += 4 - col % 4,
                    _ => break,
                }
                line = &line[1..];
            }
            if col - before >= 4 {
                ensure!(definition.is_none() || line.is_empty(), INVALID);
                line = "";
                break;
            }
            if let Some(rest) = line.strip_prefix('>') {
                ensure!(!list, INVALID);
                col += 1;
                line = rest;
                if let Some(r) = rest.strip_prefix(' ') {
                    line = r;
                    col += 1
                }
                base = col;
                quotes += 1;
                continue;
            }
            let number = line.bytes().take_while(u8::is_ascii_digit).count();
            let marker = match line.as_bytes().get(number) {
                Some(b'-' | b'+' | b'*') if number == 0 => 1,
                Some(b'.' | b')') if (1..=9).contains(&number) => number + 1,
                _ => break,
            };
            if !matches!(line.as_bytes().get(marker), Some(b' ' | b'\t')) {
                break;
            }
            list = true;
            col += marker;
            line = &line[marker..];
            if line.starts_with('\t') {
                col += 4 - col % 4
            } else {
                col += 1
            }
            line = &line[1..];
        }
        if fence.is_none() && !comment && ticks == 0 && skip_definition(line, &mut definition)? {
            continue;
        }
        let b = line.as_bytes();
        if b.is_empty() {
            continue;
        }
        if !comment && ticks == 0 && matches!(b[0], b'~' | 96) {
            let n = b.iter().take_while(|&&x| x == b[0]).count();
            if n >= 3 {
                match fence {
                    None => {
                        ensure!(b[0] != 96 || !line[n..].contains(char::from(96)), INVALID);
                        fence = Some((b[0], n, quotes, if list { col - base } else { 0 }))
                    }
                    Some((ch, k, depth, indent))
                        if b[0] == ch
                            && n >= k
                            && depth == quotes
                            && !list
                            && (indent..indent + 4).contains(&(col - base))
                            && line[n..].trim_matches([' ', '\t']).is_empty() =>
                    {
                        fence = None
                    }
                    _ => (),
                }
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        let mut stack = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if comment {
                if b[i..].starts_with(b"-->") {
                    comment = false;
                    i += 3
                } else {
                    i += 1
                }
                continue;
            }
            if b[i] == 96 {
                let n = b[i..].iter().take_while(|&&x| x == 96).count();
                if ticks == 0 {
                    ticks = n
                } else if ticks == n {
                    ticks = 0
                }
                i += n;
                continue;
            }
            if ticks != 0 {
                i += 1;
                continue;
            }
            match b[i] {
                b'\\' => {
                    i += 2;
                    continue;
                }
                b'<' if b[i..].starts_with(b"<!--") => {
                    comment = true;
                    i += 4;
                    continue;
                }
                b'<' => {
                    i += autolink_len(&line[i..])?;
                    continue;
                }
                b'!' if b.get(i + 1) == Some(&b'[') => {
                    stack.push(true);
                    i += 2;
                    continue;
                }
                b'[' => stack.push(false),
                b']' => {
                    let image = stack.pop();
                    // A label split across lines cannot be proved here.
                    ensure!(image.is_some() || b.get(i + 1) != Some(&b':'), INVALID);
                    if b.get(i + 1) == Some(&b'(') {
                        let (url, next) = link_tail(line, i + 2)?;
                        if image == Some(true) {
                            if is_kuu_inline_url(url) {
                                result.push(url)
                            } else {
                                ensure!(
                                    !url.to_ascii_lowercase().contains("kuu-inline.invalid"),
                                    INVALID
                                )
                            }
                        }
                        i = next;
                        continue;
                    }
                    ensure!(image != Some(true), INVALID);
                }
                _ => (),
            }
            i += 1;
        }
        ensure!(!stack.contains(&true), INVALID);
    }
    ensure!(
        matches!(definition, None | Some(Definition::OptionalTitle)),
        INVALID
    );
    ensure!(fence.is_none() && ticks == 0 && !comment, INVALID);
    Ok(result)
}

#[derive(Clone, Debug)]
pub(super) struct Asset {
    pub sha: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub source: String,
}
impl Asset {
    pub fn read(c: &Connection, sha: &str) -> Result<Self> {
        let (mime, size, width, height, path): (String, u64, u32, u32, String) =
            c.query_row("SELECT mime_type,byte_size,width,height,original_rel_path FROM media_assets WHERE sha256=?", [sha], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
        let ext = match mime.as_str() {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            _ => anyhow::bail!(INVALID),
        };
        let name = format!("{sha}.{ext}");
        ensure!(
            sha.len() == 64
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && path == format!("originals/{name}")
                && size > 0
                && size <= MAX_IMAGE_BYTES as u64,
            INVALID
        );
        Ok(Self {
            sha: sha.into(),
            name,
            mime,
            size,
            width,
            height,
            source: String::new(),
        })
    }
    pub fn copy_verified(
        &mut self,
        root: &Path,
        dir: &super::export::Dir,
    ) -> Result<std::fs::Metadata> {
        let original = {
            let _guard = StagedMedia::new(root)
                .publish()
                .map_err(anyhow::Error::msg)?;
            open_cached_file(root, "originals", &self.name)?
        };
        ensure!(
            original.metadata()?.is_file() && original.metadata()?.len() == self.size,
            INVALID
        );
        let mut output = dir.file(&self.name)?;
        ensure!(
            std::io::copy(&mut original.take(self.size + 1), &mut output)? == self.size,
            INVALID
        );
        output.sync_all()?;
        use std::io::Seek;
        output.rewind()?;
        let mut bytes = Vec::new();
        (&mut output).take(self.size + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == self.size && hex::encode(Sha256::digest(&bytes)) == self.sha,
            INVALID
        );
        let format = image::guess_format(&bytes)?;
        ensure!(format.to_mime_type() == self.mime, INVALID);
        let (w, h) = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format)
            .into_dimensions()?;
        ensure!(
            w > 0
                && h > 0
                && w <= MAX_IMAGE_DIMENSION
                && h <= MAX_IMAGE_DIMENSION
                && u64::from(w) * u64::from(h) <= MAX_IMAGE_PIXELS
                && (self.width == 0 || self.width == w)
                && (self.height == 0 || self.height == h),
            INVALID
        );
        image::load_from_memory_with_format(&bytes, format)?;
        self.width = w;
        self.height = h;
        Ok(output.metadata()?)
    }
}

#[cfg(test)]
#[test]
fn legacy_images_ignore_examples_and_reject_ambiguous_targets() {
    let url = "https://kuu-inline.invalid/sha256/xxx";
    let img = format!("![a [b]](<{url}>)");
    let t = char::from(96);
    let text=format!("> - ~~~md\n>   {img}\n>   ~~~\n{t}{img}{t}\n    {img}\n<!-- {img} -->\n[{url}]({url})\n{img}");
    assert_eq!(legacy(&text).unwrap(), [url]);
    for code in [
        format!("~~~\n> ~~~\n{img}\n~~~"),
        format!("> ~~~\n> > ~~~\n> {img}\n> ~~~"),
        format!(" \t{img}\n   \t{img}\n>   \t{img}"),
    ] {
        assert!(legacy(&code).unwrap().is_empty());
    }
    for title in [
        format!(r#"[说明](https://example.org/a(b) "\"{img}")"#),
        format!("[说明](<https://example.org/> '{img}')"),
        r"[说明](https://example.org/ (字面 \(文本\)))".to_string(),
    ] {
        assert!(legacy(&title).unwrap().is_empty());
    }
    assert!(legacy("[说明](dest \"未闭合").is_err());
    assert!(legacy("![x][ref]").is_err());
}

#[test]
fn legacy_autolinks_and_reference_definitions_never_authorize_images() {
    let url = format!("https://kuu-inline.invalid/sha256/{}", "a".repeat(64));
    let auto = format!("<https://example.org/![x]({url})>");
    assert!(legacy(&auto).unwrap().is_empty());
    for bad in [
        format!(r#"[说明]: https://example.org/ "![示例](<{url}>)""#),
        format!("> - [说明]: <https://example.org/>\n>   '标题\n>   ![x](<{url}>)'"),
        format!("[说明]:\n  https://example.org/\n  \"![x](<{url}>)\""),
        format!("<https://example.org/![x]({url})"),
        format!("<broken ![x]({url})>"),
        format!("< https://example.org/![x]({url})>"),
    ] {
        assert!(legacy(&bad)
            .unwrap_err()
            .to_string()
            .starts_with("InlineReferenceUnverified"));
    }
    let text = format!("[说明]: https://example.org/a(b)\n  \"跨行\n标题\"\n\n<abc+def:plain> <a.b@example.org> {auto} ![真图](<{url}>)");
    assert_eq!(legacy(&text).unwrap(), [url.as_str()]);
}
