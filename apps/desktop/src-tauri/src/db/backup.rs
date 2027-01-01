//! Logical, scoped backup. No ATTACH, WAL copies or updates to the live database.
use super::*;
use super::{
    export::{Artifact, Stage},
    media_refs::{refs, Asset},
};
use anyhow::{ensure, Result};
use rusqlite::{params_from_iter, types::Value};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Seek, Write},
};

const ACTIVE: &str = "SELECT id FROM articles WHERE is_stress=0 AND trashed_at IS NULL";
const VISIBLE_HL: &str = "SELECT id FROM highlights WHERE article_id IN (SELECT id FROM articles WHERE is_stress=0 AND trashed_at IS NULL)";
struct Projection {
    table: &'static str,
    cols: &'static str,
    filter: String,
    sort: &'static str,
}
fn projections() -> [Projection; 6] {
    [
        Projection {
            table: "articles",
            cols: "rowid,id,canonical_url,original_url,title,author,site_name,published_at,clipped_at,updated_at,status,source_type,excerpt,content_markdown,content_html,word_count,reading_time_min,tags_json,is_starred,scroll_progress,user_edited,content_revision,trash_generation,media_pinned_at,clip_frozen_at",
            filter: "is_stress=0 AND trashed_at IS NULL".into(),
            sort: "rowid",
        },
        Projection {
            table: "highlights",
            cols: "rowid,id,article_id,color,quote,prefix,suffix,paragraph_index,end_paragraph_index,start_offset,end_offset,note,tags_json,created_at,updated_at",
            filter: format!("article_id IN ({ACTIVE})"),
            sort: "rowid",
        },
        Projection {
            table: "articles_fts",
            cols: "rowid,article_id,title_tokens,excerpt_tokens,content_tokens,author_tokens",
            filter: format!("article_id IN ({ACTIVE})"),
            sort: "rowid",
        },
        Projection {
            table: "highlights_fts",
            cols: "rowid,highlight_id,article_id,quote_tokens,note_tokens",
            filter: format!("highlight_id IN ({VISIBLE_HL})"),
            sort: "rowid",
        },
        Projection {
            table: "feeds",
            cols: "id,url,canonical_feed_url,site_url,title,description,folder,fetch_interval_min,fetch_full_text,enabled,created_at,updated_at",
            filter: "1".into(),
            sort: "id",
        },
        Projection {
            table: "feed_entries",
            cols: "feed_id,guid,article_id,published_at,fetched_at",
            filter: format!("article_id IN ({ACTIVE})"),
            sort: "feed_id,guid",
        },
    ]
}
impl Projection {
    fn select(&self, source: bool) -> String {
        format!(
            "SELECT {} FROM {} WHERE {} ORDER BY {}",
            self.cols,
            self.table,
            if source { &self.filter } else { "1" },
            self.sort
        )
    }
    fn transfer(&self, src: &Connection, dst: &Connection) -> Result<()> {
        let mut query = src.prepare(&self.select(true))?;
        let n = query.column_count();
        let mut stmt = dst.prepare(&format!(
            "INSERT INTO {}({}) VALUES({})",
            self.table,
            self.cols,
            vec!["?"; n].join(",")
        ))?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let args = (0..n)
                .map(|i| row.get_ref(i).map(rusqlite::types::ToSqlOutput::Borrowed))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            stmt.execute(params_from_iter(args))?;
        }
        Ok(())
    }
}
// Independent query, typed and length-delimited: never infer the expected digest
// from the rows that happened to make it through the transfer loop.
pub(super) fn business_digest(c: &Connection, source: bool) -> Result<Vec<u8>> {
    let mut hash = Sha256::new();
    for p in projections() {
        hash.update(p.table.as_bytes());
        let mut q = c.prepare(&p.select(source))?;
        let n = q.column_count();
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..n {
                use rusqlite::types::ValueRef::*;
                let v = row.get_ref(i)?;
                hash.update([v.data_type() as u8]);
                match v {
                    Null => (),
                    Integer(x) => hash.update(x.to_be_bytes()),
                    Real(x) => hash.update(x.to_bits().to_be_bytes()),
                    Text(x) | Blob(x) => {
                        hash.update(x.len().to_be_bytes());
                        hash.update(x)
                    }
                }
            }
        }
    }
    Ok(hash.finalize().to_vec())
}

fn safe(url: &str) -> bool {
    crate::media::is_remote_image_candidate(url)
        && crate::media::validate_public_http_url(url).is_ok()
        && url.trim() == url
        && !url.chars().any(char::is_control)
}
#[derive(Default)]
struct Plan {
    assets: BTreeMap<String, Asset>,
    pinned: HashSet<String>,
    inline: HashSet<String>,
    covers: BTreeMap<String, String>,
    rows: BTreeMap<&'static str, Vec<Vec<Value>>>,
    preserved: usize,
    converted: usize,
    terminal: usize,
    unsafe_urls: usize,
}
const PENDING: &str = "article_pending_media";
const TABLES:[(&str,&str);6]=[
 ("article_media","article_id,original_url,sha256"),
 ("article_media_order","article_id,content_revision,position,original_url"),
 ("article_media_holds","article_id,sha256"),
 (PENDING,"article_id,content_revision,original_url,referrer_url,attempt_count,next_retry_at,last_error,created_at"),
 ("media_assets","sha256,original_url,mime_type,byte_size,width,height,original_rel_path,preview_rel_path,created_at"),
 ("settings","key,value_json")];
impl Plan {
    fn add(&mut self, t: &'static str, v: Vec<Value>) {
        self.rows.entry(t).or_default().push(v)
    }
    fn asset(&mut self, c: &Connection, sha: &str, source: &str, pinned: bool) -> Result<()> {
        if !self.assets.contains_key(sha) {
            self.assets.insert(sha.to_string(), Asset::read(c, sha)?);
        }
        if pinned {
            self.pinned.insert(sha.into());
        }
        if let Some(a) = self.assets.get_mut(sha) {
            if a.source.is_empty() {
                a.source = source.into()
            }
        }
        Ok(())
    }
    fn collect(c: &Connection, now: i64) -> Result<Self> {
        let mut plan = Self::default();
        let raw = Database::settings_json(c).map_err(anyhow::Error::msg)?;
        let settings = Database::validate_settings(&raw).map_err(anyhow::Error::msg)?;
        let mut v = serde_json::to_value(settings)?;
        v.as_object_mut().unwrap().retain(|k, _| {
            matches!(
                k.as_str(),
                "theme"
                    | "fontFamily"
                    | "fontSize"
                    | "contentWidth"
                    | "lineHeight"
                    | "paperGrain"
                    | "showMarginNotes"
            )
        });
        plan.add(
            "settings",
            vec!["reader_settings".to_string().into(), v.to_string().into()],
        );
        let mut q = c.prepare("SELECT id,content_revision,content_markdown,media_pinned_at IS NOT NULL,lead_image_hash,original_url,canonical_url FROM articles WHERE is_stress=0 AND trashed_at IS NULL ORDER BY id")?;
        let mut articles = q.query([])?;
        while let Some(row) = articles.next()? {
            let id: String = row.get(0)?;
            let rev: i64 = row.get(1)?;
            let pinned: bool = row.get(3)?;
            let cover: Option<String> = row.get(4)?;
            let orig: String = row.get(5)?;
            let canonical: String = row.get(6)?;
            let images = refs(c, &id, rev, row.get_ref(2)?.as_str()?)?;
            let key = || Value::Text(id.clone());
            for (pos, url) in images.order {
                plan.add(
                    "article_media_order",
                    vec![key(), rev.into(), pos.into(), url.into()],
                );
            }
            for sha in c
                .prepare_cached("SELECT sha256 FROM article_media_holds WHERE article_id=? ORDER BY sha256")?
                .query_map([&id], |r| r.get::<_, String>(0))?
            {
                let sha = sha?;
                plan.asset(c, &sha, "", true)?;
                plan.add("article_media_holds", vec![key(), sha.into()]);
            }
            let mut terminal = HashSet::new();
            let mut pending = c.prepare_cached("SELECT original_url,referrer_url,attempt_count,next_retry_at,created_at FROM article_pending_media WHERE article_id=? AND content_revision=? ORDER BY created_at,rowid")?;
            let mut rows = pending.query(params![id, rev])?;
            let cached: HashSet<_> = images.mappings.iter().map(|m| m.0.as_str()).collect();
            while let Some(r) = rows.next()? {
                let url: String = r.get(0)?;
                let count: i64 = r.get(2)?;
                let retry: i64 = r.get(3)?;
                let created: i64 = r.get(4)?;
                ensure!(count >= 0 && retry >= 0 && created >= 0, "候选记录异常");
                if count >= MAX_MEDIA_RETRY_ATTEMPTS || retry >= i64::MAX / 2 {
                    plan.terminal += 1;
                    terminal.insert(url);
                    continue;
                }
                if cached.contains(url.as_str()) {
                    continue;
                }
                if !safe(&url) {
                    plan.unsafe_urls += 1;
                    continue;
                }
                let referrer = r
                    .get::<_, Option<String>>(1)?
                    .filter(|s| (s == &orig || s == &canonical) && safe(s));
                plan.add(
                    PENDING,
                    vec![
                        key(),
                        rev.into(),
                        url.into(),
                        referrer.into(),
                        count.into(),
                        0.into(),
                        Value::Null,
                        created.into(),
                    ],
                );
                plan.preserved += 1;
            }
            if let Some(sha) = cover {
                if pinned || images.inline.contains(&sha) {
                    plan.asset(c, &sha, "", pinned)?;
                    plan.covers.insert(id.clone(), sha);
                } else {
                    ensure!(
                        images.mappings.iter().any(|(_, s)| s == &sha),
                        "UnrecoverableMediaReference"
                    );
                }
            }
            plan.inline.extend(images.inline);
            for (url, sha) in images.mappings {
                if pinned || crate::media::is_kuu_inline_url(&url) {
                    plan.asset(c, &sha, &url, pinned)?;
                    plan.add("article_media", vec![key(), url.into(), sha.into()]);
                } else {
                    ensure!(
                        safe(&url) && !terminal.contains(&url),
                        "UnrecoverableMediaReference"
                    );
                    let referrer = safe(&orig).then(|| orig.clone());
                    plan.add(
                        PENDING,
                        vec![
                            key(),
                            rev.into(),
                            url.into(),
                            referrer.into(),
                            0.into(),
                            0.into(),
                            Value::Null,
                            now.into(),
                        ],
                    );
                    plan.converted += 1;
                }
            }
        }
        Ok(plan)
    }
    fn write(&self, c: &Connection) -> Result<()> {
        for (table, cols) in TABLES.into_iter().rev() {
            let Some(items) = self.rows.get(table) else {
                continue;
            };
            let sql = format!(
                "INSERT INTO {table}({cols}) VALUES({})",
                vec!["?"; cols.split(',').count()].join(",")
            );
            let mut q = c.prepare(&sql)?;
            for row in items {
                q.execute(params_from_iter(row))?;
            }
        }
        for (id, sha) in &self.covers {
            ensure!(
                c.execute(
                    "UPDATE articles SET lead_image_hash=? WHERE id=?",
                    params![sha, id]
                )? == 1
            )
        }
        Ok(())
    }
    fn verify(&self, c: &Connection) -> Result<()> {
        for (table, cols) in TABLES {
            let mut s = c.prepare(&format!("SELECT {cols} FROM {table} ORDER BY rowid"))?;
            let mut rows = s.query([])?;
            for row in self.rows.get(table).into_iter().flatten() {
                let actual = rows
                    .next()?
                    .ok_or_else(|| anyhow::anyhow!("缺少 {table}"))?;
                for (i, v) in row.iter().enumerate() {
                    ensure!(actual.get::<_, Value>(i)? == *v, "{table} 对账失败")
                }
            }
            ensure!(rows.next()?.is_none(), "多余的 {table} 记录")
        }
        let covers = c
            .prepare("SELECT id,lead_image_hash FROM articles WHERE lead_image_hash IS NOT NULL")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;
        ensure!(covers == self.covers, "封面对账失败");
        Ok(())
    }
}

// Separate source-side oracle. No Plan rows, write order, or target values
// participate in selecting the expected relationships.
#[derive(Default)]
struct Audit {
    links: HashSet<(String, String, String)>,
    holds: HashSet<(String, String)>,
    order: HashSet<(String, i64, i64, String)>,
    covers: HashSet<(String, String)>,
    pending: HashSet<(String, i64, String, Option<String>, i64, i64)>,
    sources: BTreeMap<String, String>,
    pinned: HashSet<String>,
    inline: HashSet<String>,
    attributes: BTreeMap<String, (String, i64, i64, i64)>,
    when: i64,
    converted: usize,
    terminal: usize,
    unsafe_count: usize,
}
impl Audit {
    fn capture(src: &Connection, when: i64) -> Result<Self> {
        schema::verify_media(src, None).map_err(anyhow::Error::msg)?;
        let mut a = Self {
            when,
            ..Default::default()
        };
        let mut q=src.prepare("SELECT m.article_id,m.original_url,m.sha256,a.media_pinned_at IS NOT NULL,a.content_revision,a.original_url
            FROM article_media m JOIN articles a ON a.id=m.article_id WHERE a.trashed_at IS NULL AND a.is_stress=0 ORDER BY a.id,m.rowid")?;
        let mut rows = q.query([])?;
        let mut remote = HashSet::new();
        let mut recoverable = HashSet::new();
        while let Some(r) = rows.next()? {
            let (id, url, sha, pinned): (String, String, String, bool) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let inline = url == format!("https://kuu-inline.invalid/sha256/{sha}");
            if inline {
                a.inline.insert(sha.clone());
            }
            if pinned {
                a.pinned.insert(sha.clone());
            }
            if pinned || inline {
                a.sources.entry(sha.clone()).or_insert_with(|| url.clone());
                a.links.insert((id, url, sha));
            } else {
                ensure!(safe(&url), "UnrecoverableMediaReference");
                let orig: String = r.get(5)?;
                recoverable.insert((id.clone(), sha));
                remote.insert((id.clone(), url.clone()));
                a.pending
                    .insert((id, r.get(4)?, url, safe(&orig).then_some(orig), 0, when));
                a.converted += 1;
            }
        }
        a.holds = src
            .prepare(&format!("SELECT article_id,sha256 FROM article_media_holds WHERE article_id IN ({ACTIVE})"))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (_, sha) in &a.holds {
            a.pinned.insert(sha.clone());
            a.sources.entry(sha.clone()).or_default();
        }
        let inline_links: HashSet<_> = a
            .links
            .iter()
            .filter(|(_, u, _)| u.starts_with("https://kuu-inline.invalid/"))
            .map(|(id, _, s)| (id.clone(), s.clone()))
            .collect();
        let mut q = src.prepare("SELECT id,lead_image_hash,media_pinned_at IS NOT NULL FROM articles WHERE is_stress=0 AND trashed_at IS NULL AND lead_image_hash IS NOT NULL")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let pair: (String, String) = (r.get(0)?, r.get(1)?);
            let pinned = r.get::<_, bool>(2)?;
            if pinned {
                a.pinned.insert(pair.1.clone());
            }
            if pinned || inline_links.contains(&pair) {
                a.sources.entry(pair.1.clone()).or_default();
                a.covers.insert(pair);
            } else {
                ensure!(recoverable.contains(&pair), "UnrecoverableMediaReference");
            }
        }
        a.order = src
            .prepare("SELECT o.article_id,o.content_revision,o.position,o.original_url FROM article_media_order o JOIN articles a ON a.id=o.article_id AND a.content_revision=o.content_revision WHERE a.trashed_at IS NULL AND a.is_stress=0")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut q=src.prepare("SELECT p.article_id,p.content_revision,p.original_url,p.referrer_url,p.attempt_count,p.created_at,
            p.next_retry_at,a.original_url,a.canonical_url,m.sha256
            FROM article_pending_media p JOIN articles a ON a.id=p.article_id AND a.content_revision=p.content_revision
            LEFT JOIN article_media m ON m.article_id=p.article_id AND m.original_url=p.original_url
            WHERE a.is_stress=0 AND a.trashed_at IS NULL")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let (id, url, attempts): (String, String, i64) = (r.get(0)?, r.get(2)?, r.get(4)?);
            if attempts >= MAX_MEDIA_RETRY_ATTEMPTS || r.get::<_, i64>(6)? >= i64::MAX / 2 {
                ensure!(!remote.contains(&(id, url)), "terminal conversion");
                a.terminal += 1;
                continue;
            }
            if r.get::<_, Option<String>>(9)?.is_some() {
                continue;
            }
            if !safe(&url) {
                a.unsafe_count += 1;
                continue;
            }
            let original: String = r.get(7)?;
            let canonical: String = r.get(8)?;
            let referrer = r
                .get::<_, Option<String>>(3)?
                .filter(|s| safe(s) && (*s == original || *s == canonical));
            a.pending
                .insert((id, r.get(1)?, url, referrer, attempts, r.get(5)?));
        }
        let mut q = src.prepare("SELECT mime_type,byte_size,width,height FROM media_assets WHERE sha256=?")?;
        for sha in a.sources.keys() {
            a.attributes.insert(
                sha.clone(),
                q.query_row([sha], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?,
            );
        }
        Ok(a)
    }

    fn verify(&self, dst: &Connection, stats: &serde_json::Value) -> Result<()> {
        macro_rules! compare {
            ($field:ident,$sql:expr,$map:expr) => {{
                let actual = dst
                    .prepare($sql)?
                    .query_map([], $map)?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                ensure!(
                    actual == self.$field,
                    concat!("BackupMismatch:", stringify!($field))
                );
            }};
        }
        compare!(
            links,
            "SELECT article_id,original_url,sha256 FROM article_media",
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        );
        compare!(covers, "SELECT id,lead_image_hash FROM articles WHERE lead_image_hash IS NOT NULL", |r| Ok((r.get(0)?, r.get(1)?)));
        compare!(order, "SELECT article_id,content_revision,position,original_url FROM article_media_order", |r| Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?
        )));
        compare!(
            holds,
            "SELECT article_id,sha256 FROM article_media_holds",
            |r| Ok((r.get(0)?, r.get(1)?))
        );
        compare!(pending, "SELECT article_id,content_revision,original_url,referrer_url,attempt_count,created_at FROM article_pending_media", |r| Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?
        )));
        ensure!(
            !dst.prepare("SELECT 1 FROM article_pending_media WHERE next_retry_at<>0 OR last_error IS NOT NULL")?.exists([])?,
            "BackupMismatch:pending"
        );
        let actual = dst
            .prepare("SELECT sha256,original_url FROM media_assets")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;
        ensure!(
            actual == self.sources && !dst.prepare("SELECT 1 FROM media_assets WHERE created_at<>? OR picgo_url IS NOT NULL OR picgo_uploaded_at IS NOT NULL OR original_rel_path<>preview_rel_path")?.exists([self.when])?,
            "BackupMismatch:assets"
        );
        let mut q = dst.prepare("SELECT mime_type,byte_size,width,height FROM media_assets WHERE sha256=?")?;
        let mut bytes = 0;
        for (sha, (mime, size, w, h)) in &self.attributes {
            let (m, n, width, height): (String, i64, i64, i64) =
                q.query_row([sha], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            ensure!(
                &m == mime
                    && n == *size
                    && width > 0
                    && height > 0
                    && (*w == 0 || *w == width)
                    && (*h == 0 || *h == height),
                "BackupMismatch:attributes"
            );
            bytes += size;
        }
        ensure!(
            *stats
                == json!({"includedUniqueSha":self.sources.len(),"includedBytes":bytes,"pinnedOrHeldUniqueSha":self.pinned.len(),"inlineUniqueSha":self.inline.len(),"convertedToPending":self.converted,"preservedPending":self.pending.len()-self.converted,"excludedTerminalPending":self.terminal,"excludedUnsafePending":self.unsafe_count}),
            "BackupMismatch:stats"
        );
        Ok(())
    }
}

fn verify_files(root: &Path, identities: &BTreeMap<String, std::fs::Metadata>) -> Result<()> {
    let expected: HashSet<_> = identities.keys().map(std::ffi::OsString::from).collect();
    let names = std::fs::read_dir(root.join("originals"))?
        .map(|e| e.map(|v| v.file_name()))
        .collect::<std::io::Result<HashSet<_>>>()?;
    ensure!(expected == names, "BackupMismatch:filenames");
    for (name, identity) in identities {
        let path = root.join("originals").join(name);
        ensure!(
            super::export::same(&path, identity),
            "BackupMismatch:identity"
        );
        let mut file = crate::media::open_cached_file(root, "originals", name)?;
        let mut hash = Sha256::new();
        let n = std::io::copy(&mut file, &mut hash)?;
        ensure!(
            n == identity.len()
                && name.split('.').next() == Some(hex::encode(hash.finalize()).as_str()),
            "BackupMismatch:sha256"
        );
        ensure!(
            super::export::same(&path, identity) && super::export::same(&path, &file.metadata()?),
            "BackupMismatch:identity"
        );
    }
    Ok(())
}

static JOBS: std::sync::LazyLock<Mutex<HashSet<PathBuf>>> =
    std::sync::LazyLock::new(Default::default);
struct Permit(PathBuf);
impl Drop for Permit {
    fn drop(&mut self) {
        JOBS.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
pub(crate) fn backup(db: &Database, downloads: &Path) -> Result<Artifact> {
    let path = db.inner.db_path.with_file_name(".kuu-backup.lock");
    ensure!(
        JOBS.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.clone()),
        "已有备份正在进行"
    );
    let _permit = Permit(path.clone());
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = opts.open(path)?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("已有备份正在进行"))?;
    snapshot(db, downloads, || Ok(()))
}
fn snapshot(
    db: &Database,
    downloads: &Path,
    after_snapshot: impl FnOnce() -> Result<()>,
) -> Result<Artifact> {
    let stage = Stage::new(downloads, "Backups")?;
    let mut file = stage.dir.file("kuu.sqlite")?;
    let path = stage.dir.path.join("kuu.sqlite");
    let mut dst = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    dst.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY; PRAGMA synchronous=FULL")?;
    schema::initialize(&mut dst, false).map_err(anyhow::Error::msg)?;
    let (now, digest, mut plan, audit) = {
        let mut src = open_readonly_connection(&db.inner.db_path).map_err(anyhow::Error::msg)?;
        let tx = src.transaction()?;
        let digest = business_digest(&tx, true)?;
        let now = Utc::now();
        let audit = Audit::capture(&tx, now.timestamp_millis())?;
        let first = dst.transaction()?;
        for p in projections() {
            p.transfer(&tx, &first)?
        }
        let plan = Plan::collect(&tx, now.timestamp_millis())?;
        tx.commit()?;
        first.commit()?;
        (now, digest, plan, audit)
    };
    // No transaction while acquiring publication locks. The strong Database
    // reference keeps the instance lock (and thus startup-only GC) pinned.
    after_snapshot()?;
    let media = stage.dir.child("media", true)?;
    let originals = media.child("originals", true)?;
    let mut entries = Vec::new();
    let mut total = 0;
    let mut identities = BTreeMap::new();
    for a in plan.assets.values_mut() {
        identities.insert(
            a.name.clone(),
            a.copy_verified(db.media_root(), &originals)?,
        );
        total += a.size;
        let rel = format!("originals/{}", a.name);
        entries.push(
            json!({"sha256":a.sha,"path":format!("media/{rel}"),"bytes":a.size,"mime":a.mime}),
        );
        plan.rows.entry("media_assets").or_default().push(vec![
            a.sha.clone().into(),
            a.source.clone().into(),
            a.mime.clone().into(),
            (a.size as i64).into(),
            a.width.into(),
            a.height.into(),
            rel.clone().into(),
            rel.into(),
            now.timestamp_millis().into(),
        ]);
    }
    originals.sync()?;
    media.sync()?;
    ensure!(
        std::fs::read_dir(&originals.path)?.count() == entries.len(),
        "多余媒体文件"
    );
    let tx = dst.transaction()?;
    plan.write(&tx)?;
    let stats = json!({"includedUniqueSha":entries.len(),"includedBytes":total,"pinnedOrHeldUniqueSha":plan.pinned.len(),"inlineUniqueSha":plan.inline.len(),"convertedToPending":plan.converted,"preservedPending":plan.preserved,"excludedTerminalPending":plan.terminal,"excludedUnsafePending":plan.unsafe_urls});
    audit.verify(&tx, &stats)?;
    plan.verify(&tx)?;
    ensure!(business_digest(&tx, false)? == digest, "备份业务记录不一致");
    schema::verify(&tx).map_err(anyhow::Error::msg)?;
    let count = |t: &str| {
        tx.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
            r.get::<_, usize>(0)
        })
    };
    ensure!(
        count(PENDING)? == plan.preserved + plan.converted
            && count("media_assets")? == entries.len()
    );
    let counts = json!({"articles":count("articles")?,"highlights":count("highlights")?,"feeds":count("feeds")?,"feedEntries":count("feed_entries")?,"mediaAssets":entries.len(),"pendingMedia":count(PENDING)?});
    tx.commit()?;
    dst.close().map_err(|(_, e)| e)?;
    file.sync_all()?;
    file.rewind()?;
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut file, &mut hash)?;
    ensure!(size == file.metadata()?.len() && super::export::same(&path, &file.metadata()?));
    let manifest = json!({
 "format":"kuu-backup","formatVersion":1,"schemaVersion":CURRENT_SCHEMA_VERSION,
 "createdAt":now.to_rfc3339(),"appVersion":env!("CARGO_PKG_VERSION"),"scope":"active-non-stress","mediaScope":"pinned_and_inline",
 "mediaStats":stats,
 "complete":true,"database":{"path":"kuu.sqlite","bytes":size,"sha256":hex::encode(hash.finalize())},"counts":counts,"media":entries});
    let mut f = stage.dir.file("manifest.json")?;
    f.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
    f.sync_all()?;
    let name = format!(
        "Kuu-Backup-{}-{}",
        now.with_timezone(&chrono::Local).format("%Y%m%d-%H%M%S"),
        &Uuid::new_v4().simple().to_string()[..12]
    );
    media.check()?;
    originals.check()?;
    verify_files(&media.path, &identities)?;
    stage.finish(&name, None)
}

#[cfg(test)]
mod tests {
    use super::super::export::resolve;
    use super::*;
    use std::fs;

    fn seed(c: &Connection) {
        c.execute_batch("INSERT INTO articles(rowid,id,canonical_url,original_url,title,clipped_at,updated_at,source_type,content_markdown,is_stress,trashed_at)
 VALUES(400,'rss','https://site.org/a','https://site.org/a','正式',5,6,'rss','内容',0,NULL),
 (410,'gone','https://site.org/a','old','已删除',5,6,'rss','回收',0,4),
 (470,'bench','bench','bench','压测',5,6,'rss','压测',1,NULL);
 INSERT INTO articles_fts(rowid,article_id,title_tokens) SELECT rowid,id,title FROM articles WHERE rowid>=400;
 INSERT INTO feeds(id,url,canonical_feed_url,title,created_at,updated_at,last_error) VALUES('f','https://site.org/rss','feed','RSS',1,2,'private-error');
 INSERT INTO feed_entries VALUES('f','a','rss',NULL,1),('f','b','gone',NULL,1),('f','c','bench',NULL,1);
 INSERT OR REPLACE INTO settings VALUES('reader_settings','{\"theme\":\"ink\",\"device\":\"private-key\"}');
 UPDATE articles SET obsidian_article_path='private-path'").unwrap();
    }
    #[tokio::test]
    async fn isolated_restore_projection_assets_pending_and_reconciliation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path()).unwrap();
        let c = Connection::open(&db.inner.db_path)?;
        let id: String = c.query_row("SELECT id FROM articles", [], |r| r.get(0))?;
        seed(&c);
        let mut a = generate_synthetic_stress_image(db.media_root(), 1).unwrap();
        let sha = a.sha256.clone();
        db.attach_media_to_article("rss".into(), 1, {
            a.original_url = "https://cdn.site.org/remote".into();
            a.clone()
        })
        .await
        .unwrap();
        a.original_url = "https://cdn.site.org/pinned".into();
        db.attach_media_to_article(id.clone(), 1, a).await.unwrap();
        let mut b = generate_synthetic_stress_image(db.media_root(), 2).unwrap();
        let url = format!("https://kuu-inline.invalid/sha256/{}", b.sha256);
        b.original_url = url.clone();
        db.attach_media_to_article("rss".into(), 1, b)
            .await
            .unwrap();
        c.execute("INSERT INTO article_media_order VALUES('rss',1,2,?)", [url])?;
        c.execute(
            "INSERT INTO article_media_holds VALUES(?,?)",
            params![id, sha],
        )?;
        c.execute_batch(
            "INSERT INTO articles(id,canonical_url,original_url,title,clipped_at,updated_at,content_markdown,media_pinned_at,clip_frozen_at)
 VALUES('clip','https://site.org/clip','https://site.org/clip','clip',7,7,'body without an image',7,7);
 INSERT INTO articles_fts(rowid,article_id,title_tokens) SELECT rowid,id,title FROM articles WHERE id='clip';
 UPDATE media_assets SET original_url='stress-secret',created_at=99,picgo_url='hidden';
 INSERT INTO article_pending_media VALUES
 ('clip',1,'https://cdn.site.org/cover','https://other.net/',5,200,'private',11),
 ('rss',1,'https://cdn.site.org/terminal',NULL,6,0,'private',11),
 ('rss',1,'https://cdn.site.org/permanent',NULL,1,9223372036854775807,'private',11),
 ('rss',1,'http://127.0.0.1/private',NULL,1,2,NULL,11),
 ('rss',2,'https://cdn.site.org/stale',NULL,0,0,NULL,11)",
        )?;
        let expected = business_digest(&c, true)?;
        let artifact = backup(&db, dir.path())?;
        assert_eq!(expected, business_digest(&c, true)?);
        let root = resolve(&artifact.artifact_id)?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("manifest.json"))?)?;
        assert_eq!(
            manifest["mediaStats"],
            json!({"includedUniqueSha":2,"includedBytes":manifest["mediaStats"]["includedBytes"],"pinnedOrHeldUniqueSha":1,"inlineUniqueSha":1,"convertedToPending":1,"preservedPending":1,"excludedTerminalPending":2,"excludedUnsafePending":1})
        );
        assert_eq!(manifest["counts"]["feedEntries"], 1);
        let restore = tempfile::tempdir()?;
        let bytes = fs::read(root.join("kuu.sqlite"))?;
        assert_eq!(
            manifest["database"]["sha256"],
            hex::encode(Sha256::digest(&bytes))
        );
        fs::write(restore.path().join("kuu.sqlite"), &bytes)?;
        fs::create_dir_all(restore.path().join("media/originals"))?;
        let mut total = 0;
        for entry in manifest["media"].as_array().unwrap() {
            let path = entry["path"].as_str().unwrap();
            let bytes = fs::read(root.join(path))?;
            assert_eq!(hex::encode(Sha256::digest(&bytes)), entry["sha256"]);
            total += bytes.len();
            fs::write(restore.path().join(path), bytes)?;
        }
        assert_eq!(
            total,
            manifest["mediaStats"]["includedBytes"].as_u64().unwrap() as usize
        );
        let restored = Database::open(restore.path()).unwrap();
        let out = Connection::open(&restored.inner.db_path)?;
        assert_eq!(business_digest(&out, false)?, expected);
        schema::verify(&out).unwrap();
        assert!(restored.can_read_media(sha.clone()).await.unwrap());
        assert!(
            crate::media::read_cached_media_bytes(restored.media_root(), "preview", &sha).is_ok()
        );
        let settings = Database::settings_json(&out).unwrap();
        assert_eq!(settings.as_object().unwrap().len(), 7);
        assert_eq!(settings["theme"], "ink");
        for sql in [
            "SELECT 1 FROM media_assets WHERE created_at=99 OR original_url='stress-secret' OR picgo_url IS NOT NULL",
            "SELECT 1 FROM feeds WHERE last_error IS NOT NULL",
            "SELECT 1 FROM articles WHERE obsidian_article_path IS NOT NULL OR (id='rss' AND lead_image_hash IS NOT NULL)",
            "SELECT 1 FROM article_pending_media WHERE last_error IS NOT NULL OR next_retry_at!=0 OR referrer_url='https://other.net/'",
        ] {
            assert!(!out.prepare(sql)?.exists([])?)
        }
        let when = chrono::DateTime::parse_from_rfc3339(manifest["createdAt"].as_str().unwrap())?
            .timestamp_millis();
        let src = c.unchecked_transaction()?;
        let audit = Audit::capture(&src, when)?;
        src.commit()?;
        let check = || audit.verify(&out, &manifest["mediaStats"]);
        check()?;
        out.execute_batch("SAVEPOINT damage; UPDATE articles SET title='changed'")?;
        assert_ne!(expected, business_digest(&out, false)?);
        out.execute_batch("ROLLBACK TO damage; UPDATE articles_fts SET title_tokens='changed'")?;
        assert_ne!(expected, business_digest(&out, false)?);
        out.execute_batch("ROLLBACK TO damage; CREATE TEMP TABLE original AS SELECT * FROM article_media;
            UPDATE article_media SET sha256=(SELECT o.sha256 FROM original o WHERE o.article_id<>article_media.article_id)")?;
        assert_eq!(check().unwrap_err().to_string(), "BackupMismatch:links");
        out.execute_batch("ROLLBACK TO damage;UPDATE articles SET lead_image_hash=NULL")?;
        assert_eq!(check().unwrap_err().to_string(), "BackupMismatch:covers");
        out.execute_batch("ROLLBACK TO damage;UPDATE article_pending_media SET attempt_count=0")?;
        assert_eq!(check().unwrap_err().to_string(), "BackupMismatch:pending");
        out.execute_batch("ROLLBACK TO damage;UPDATE media_assets SET created_at=0")?;
        assert_eq!(check().unwrap_err().to_string(), "BackupMismatch:assets");
        out.execute_batch("ROLLBACK TO damage; RELEASE damage")?;
        check()?;
        let media = root.join("media");
        let mut identities = BTreeMap::new();
        for entry in fs::read_dir(media.join("originals"))? {
            let entry = entry?;
            identities.insert(entry.file_name().into_string().unwrap(), entry.metadata()?);
        }
        verify_files(&media, &identities)?;
        let file = media
            .join("originals")
            .join(identities.keys().next().unwrap());
        let renamed = file.with_extension("other");
        fs::rename(&file, &renamed)?;
        assert_eq!(
            verify_files(&media, &identities).unwrap_err().to_string(),
            "BackupMismatch:filenames"
        );
        fs::copy(&renamed, &file)?;
        fs::rename(&renamed, root.join("saved"))?;
        assert_eq!(
            verify_files(&media, &identities).unwrap_err().to_string(),
            "BackupMismatch:identity"
        );
        fs::rename(root.join("saved"), &file)?;
        fs::write(&file, b"bad")?;
        assert_eq!(
            verify_files(&media, &identities).unwrap_err().to_string(),
            "BackupMismatch:sha256"
        );
        let cover = "https://cdn.site.org/cover".to_string();
        assert_eq!(
            out.query_row("SELECT attempt_count FROM article_pending_media WHERE original_url=?", [&cover], |r| r.get::<_, i64>(0))?,
            5
        );
        assert_eq!(
            restored
                .check_media_download_eligibility(
                    0,
                    "clip".into(),
                    1,
                    cover.clone(),
                    MediaJobKind::ManualRetry,
                    1
                )
                .await
                .unwrap(),
            MediaDownloadEligibility::Proceed
        );
        // BAK-11: route only the test transport to a loopback fixture. Preserve
        // the real restored URL and attempt count for both database checks.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/cover", listener.local_addr()?);
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(96, 80).write_to(&mut png, image::ImageFormat::Png)?;
        let png = png.into_inner();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(request.len() < 8192);
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET /cover "));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n",
                png.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&png).await.unwrap();
        });
        let crate::media::SafeHttpResponse::Ok { bytes, .. } =
            crate::media::fetch_http_bytes_allow_loopback_for_test(&endpoint, Default::default())
                .await
                .map_err(anyhow::Error::msg)?
        else {
            panic!("expected a fresh image")
        };
        server.await?;
        let recovered =
            crate::media::sanitize_and_store_image(restored.media_root(), &bytes, &cover)
                .map_err(anyhow::Error::msg)?;
        let expected_sha = recovered.sha256.clone();
        assert!(restored
            .attach_downloaded_media(0, "clip".into(), 1, recovered, MediaJobKind::ManualRetry)
            .await
            .unwrap());
        assert!(out
            .prepare(
                "SELECT 1 FROM articles a JOIN article_media m ON a.id=m.article_id
            WHERE a.id='clip' AND a.lead_image_hash=m.sha256 AND m.sha256=? AND m.original_url=?"
            )?
            .exists([&expected_sha, &cover])?);
        assert!(!out
            .prepare("SELECT 1 FROM article_pending_media WHERE original_url=?")?
            .exists([cover])?);
        drop(out);
        drop(restored);
        let reopened = Database::open(restore.path()).unwrap();
        assert_eq!(
            reopened
                .list_articles(ArticleListQuery {
                    search: Some("正式".into()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .total_count,
            1
        );
        Ok(())
    }
    #[tokio::test]
    async fn snapshot_survives_concurrent_mutation_and_purge() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::open(root.path()).unwrap();
        let c = Connection::open(&db.inner.db_path)?;
        let id: String = c.query_row("SELECT id FROM articles", [], |r| r.get(0))?;
        let mut a = generate_synthetic_stress_image(db.media_root(), 1).unwrap();
        a.original_url = "https://cdn.example.org/p.jpg".into();
        db.attach_media_to_article(id, 1, a).await.unwrap();
        let digest = business_digest(&c, true)?;
        let artifact = snapshot(&db, root.path(), || {
            c.execute_batch("PRAGMA foreign_keys=ON; UPDATE highlights SET note='changed'; DELETE FROM highlights_fts; DELETE FROM articles_fts; DELETE FROM articles; DELETE FROM media_assets")?;
            Ok(())
        })?;
        let target = resolve(&artifact.artifact_id)?;
        assert_eq!(
            business_digest(&Connection::open(target.join("kuu.sqlite"))?, false)?,
            digest
        );
        assert_eq!(fs::read_dir(target.join("media/originals"))?.count(), 1);
        let empty = backup(&db, root.path())?;
        let restored = Database::open(&resolve(&empty.artifact_id)?).unwrap();
        assert_eq!(
            restored
                .list_articles(Default::default())
                .await
                .unwrap()
                .total_count,
            0
        );
        Ok(())
    }
    #[tokio::test]
    async fn mapped_inline_in_definition_or_autolink_cannot_publish_backup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::open(root.path()).unwrap();
        let c = Connection::open(&db.inner.db_path)?;
        let id: String = c.query_row("SELECT id FROM articles", [], |r| r.get(0))?;
        let mut asset = generate_synthetic_stress_image(db.media_root(), 8).unwrap();
        let url = format!("https://kuu-inline.invalid/sha256/{}", asset.sha256);
        asset.original_url = url.clone();
        db.attach_media_to_article(id.clone(), 1, asset)
            .await
            .unwrap();
        for body in [
            format!(r#"[说明]: https://example.org/ "![示例](<{url}>)""#),
            format!("<https://example.org/![x]({url})>"),
        ] {
            c.execute(
                "UPDATE articles SET content_markdown=? WHERE id=?",
                params![body, id],
            )?;
            let e = backup(&db, root.path()).err().unwrap();
            assert!(
                e.to_string().starts_with("InlineReferenceUnverified"),
                "{e}"
            );
            assert_eq!(fs::read_dir(root.path().join("Kuu/Backups"))?.count(), 0);
        }
        c.execute(
            "UPDATE articles SET content_markdown=? WHERE id=?",
            params![format!("![真图](<{url}>)"), id],
        )?;
        backup(&db, root.path())?;
        Ok(())
    }

    #[tokio::test]
    async fn lock_conflict_damage_and_unrecoverable_covers_never_publish() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::open(root.path()).unwrap();
        let second = Database::open(root.path()).unwrap();
        let lock = File::create(root.path().join(".kuu-backup.lock"))?;
        lock.lock()?;
        assert!(backup(&second, root.path()).is_err());
        drop(lock);
        let c = Connection::open(&db.inner.db_path)?;
        seed(&c);
        let run = || backup(&db, root.path());
        let good = resolve(&run()?.artifact_id)?;
        let mut image = generate_synthetic_stress_image(db.media_root(), 1).unwrap();
        image.original_url = "https://cdn.example.org/image".into();
        let file = db.media_root().join(&image.original_rel_path);
        db.attach_media_to_article("rss".into(), 1, image)
            .await
            .unwrap();
        c.execute_batch("UPDATE article_media SET original_url='http://localhost/x'")?;
        assert!(run().is_err());
        c.execute_batch("DELETE FROM article_media")?;
        assert!(run().is_err());
        c.execute_batch("UPDATE articles SET media_pinned_at=1 WHERE id='rss'; UPDATE media_assets SET width=3")?;
        assert!(run().is_err());
        c.execute_batch("UPDATE media_assets SET width=0")?;
        fs::write(file, b"bad")?;
        assert!(run().is_err());
        for kind in [
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::PermissionDenied,
        ] {
            assert!(snapshot(&db, root.path(), || Err(std::io::Error::from(kind).into())).is_err());
        }
        assert!(good.join("manifest.json").is_file());
        assert_eq!(fs::read_dir(good.parent().unwrap())?.count(), 1);
        Ok(())
    }
}
