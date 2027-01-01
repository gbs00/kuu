use super::*;
pub(super) const LEGACY: &str = r#"CREATE TABLE IF NOT EXISTS articles (
            id TEXT PRIMARY KEY NOT NULL,
            canonical_url TEXT NOT NULL UNIQUE,
            original_url TEXT NOT NULL,
            title TEXT NOT NULL,
            author TEXT,
            site_name TEXT,
            published_at TEXT,
            clipped_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'inbox',
            source_type TEXT NOT NULL DEFAULT 'clip',
            excerpt TEXT NOT NULL DEFAULT '',
            content_markdown TEXT NOT NULL,
            content_html TEXT NOT NULL DEFAULT '',
            word_count INTEGER NOT NULL DEFAULT 0,
            reading_time_min INTEGER NOT NULL DEFAULT 1,
            tags_json TEXT NOT NULL DEFAULT '[]',
            lead_image_hash TEXT,
            is_starred INTEGER NOT NULL DEFAULT 0,
            scroll_progress REAL NOT NULL DEFAULT 0.0,
            user_edited INTEGER NOT NULL DEFAULT 0,
            is_stress INTEGER NOT NULL DEFAULT 0,
            content_revision INTEGER NOT NULL DEFAULT 1,
            obsidian_article_path TEXT,
            obsidian_notes_path TEXT,
            obsidian_synced_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS highlights (
            id TEXT PRIMARY KEY NOT NULL,
            article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
            color TEXT NOT NULL DEFAULT 'amber',
            quote TEXT NOT NULL,
            prefix TEXT NOT NULL DEFAULT '',
            suffix TEXT NOT NULL DEFAULT '',
            paragraph_index INTEGER NOT NULL DEFAULT 0,
            end_paragraph_index INTEGER NOT NULL DEFAULT 0,
            start_offset INTEGER NOT NULL DEFAULT 0,
            end_offset INTEGER NOT NULL DEFAULT 0,
            note TEXT NOT NULL DEFAULT '',
            tags_json TEXT NOT NULL DEFAULT '[]',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS media_assets (
            sha256 TEXT PRIMARY KEY,
            original_url TEXT NOT NULL,
            mime_type TEXT NOT NULL,
            byte_size INTEGER NOT NULL,
            width INTEGER NOT NULL DEFAULT 0,
            height INTEGER NOT NULL DEFAULT 0,
            original_rel_path TEXT NOT NULL,
            preview_rel_path TEXT NOT NULL,
            picgo_url TEXT,
            picgo_uploaded_at INTEGER,
            created_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS article_media (
            article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
            original_url TEXT NOT NULL,
            sha256 TEXT NOT NULL REFERENCES media_assets(sha256) ON DELETE CASCADE,
            PRIMARY KEY (article_id, original_url)
        );

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value_json TEXT NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS articles_fts USING fts5(
            article_id UNINDEXED,
            title_tokens,
            excerpt_tokens,
            content_tokens,
            author_tokens,
            tokenize='unicode61'
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS highlights_fts USING fts5(
            highlight_id UNINDEXED,
            article_id UNINDEXED,
            quote_tokens,
            note_tokens,
            tokenize='unicode61'
        );"#;
pub(super) const RSS: &str = r#"CREATE TABLE IF NOT EXISTS feeds (
                id TEXT PRIMARY KEY NOT NULL,
                url TEXT NOT NULL,
                canonical_feed_url TEXT NOT NULL UNIQUE,
                site_url TEXT,
                title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                folder TEXT NOT NULL DEFAULT '',
                fetch_interval_min INTEGER NOT NULL DEFAULT 30,
                fetch_full_text INTEGER NOT NULL DEFAULT 0,
                enabled INTEGER NOT NULL DEFAULT 1,
                etag TEXT,
                last_modified TEXT,
                etag_source_url TEXT,
                last_fetched_at INTEGER,
                last_success_at INTEGER,
                last_error TEXT,
                consecutive_errors INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS feed_entries (
                feed_id TEXT NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
                guid TEXT NOT NULL,
                article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
                published_at TEXT,
                fetched_at INTEGER NOT NULL,
                PRIMARY KEY (feed_id, guid)
            );

            CREATE INDEX IF NOT EXISTS idx_feed_entries_article ON feed_entries(article_id);
            CREATE INDEX IF NOT EXISTS idx_feed_entries_feed_fetched ON feed_entries(feed_id, fetched_at DESC);

            CREATE TABLE IF NOT EXISTS article_pending_media (
                article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
                content_revision INTEGER NOT NULL,
                original_url TEXT NOT NULL,
                referrer_url TEXT,
                attempt_count INTEGER NOT NULL DEFAULT 0,
                next_retry_at INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (article_id, content_revision, original_url)
            );

            CREATE INDEX IF NOT EXISTS idx_article_pending_media_due
                ON article_pending_media(next_retry_at, created_at);"#;
pub(super) const COMPAT: &str = r#"CREATE TABLE IF NOT EXISTS article_media_order (
            article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
            content_revision INTEGER NOT NULL,
            position INTEGER NOT NULL,
            original_url TEXT NOT NULL,
            PRIMARY KEY (article_id, content_revision, position)
        );
        CREATE TABLE IF NOT EXISTS article_pending_media (
            article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
            content_revision INTEGER NOT NULL,
            original_url TEXT NOT NULL,
            referrer_url TEXT,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            next_retry_at INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (article_id, content_revision, original_url)
        );
        CREATE INDEX IF NOT EXISTS idx_media_sha_article ON article_media(sha256,article_id);
        CREATE INDEX IF NOT EXISTS idx_article_pending_media_due
            ON article_pending_media(next_retry_at, created_at);"#;
pub(super) const ARTICLE: &str = r#"CREATE TABLE articles_v4 (
    id TEXT PRIMARY KEY NOT NULL,
    canonical_url TEXT NOT NULL,
    original_url TEXT NOT NULL,
    title TEXT NOT NULL,
    author TEXT,
    site_name TEXT,
    published_at TEXT,
    clipped_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'inbox',
    source_type TEXT NOT NULL DEFAULT 'clip',
    excerpt TEXT NOT NULL DEFAULT '',
    content_markdown TEXT NOT NULL,
    content_html TEXT NOT NULL DEFAULT '',
    word_count INTEGER NOT NULL DEFAULT 0,
    reading_time_min INTEGER NOT NULL DEFAULT 1,
    tags_json TEXT NOT NULL DEFAULT '[]',
    lead_image_hash TEXT,
    is_starred INTEGER NOT NULL DEFAULT 0,
    scroll_progress REAL NOT NULL DEFAULT 0.0,
    user_edited INTEGER NOT NULL DEFAULT 0,
    is_stress INTEGER NOT NULL DEFAULT 0,
    content_revision INTEGER NOT NULL DEFAULT 1,
    obsidian_article_path TEXT,
    obsidian_notes_path TEXT,
    obsidian_synced_at INTEGER,
    trashed_at INTEGER,
    trash_generation INTEGER NOT NULL DEFAULT 0
        CHECK (trash_generation >= 0),
    media_pinned_at INTEGER,
    clip_frozen_at INTEGER
);"#;
pub(super) const COPY: &str = r#"INSERT INTO articles_v4 (
    rowid, id, canonical_url, original_url, title, author, site_name,
    published_at, clipped_at, updated_at, status, source_type, excerpt,
    content_markdown, content_html, word_count, reading_time_min, tags_json,
    lead_image_hash, is_starred, scroll_progress, user_edited, is_stress,
    content_revision, obsidian_article_path, obsidian_notes_path,
    obsidian_synced_at, trashed_at, trash_generation, media_pinned_at,
    clip_frozen_at
)
SELECT
    a.rowid, a.id, a.canonical_url, a.original_url, a.title, a.author, a.site_name,
    a.published_at, a.clipped_at, a.updated_at, a.status, a.source_type, a.excerpt,
    a.content_markdown, a.content_html, a.word_count, a.reading_time_min, a.tags_json,
    a.lead_image_hash, a.is_starred, a.scroll_progress, a.user_edited, a.is_stress,
    a.content_revision, a.obsidian_article_path, a.obsidian_notes_path,
    a.obsidian_synced_at,
    CASE WHEN a.status='trash' THEN ?1 END,
    0,
    CASE
      WHEN a.is_stress=0 AND a.source_type IN ('clip','manual') THEN a.clipped_at
      WHEN a.is_stress=0 AND (
        a.status IN ('library','archive') OR a.is_starred=1 OR a.user_edited=1
        OR EXISTS (SELECT 1 FROM highlights h WHERE h.article_id=a.id)
      ) THEN ?1
    END,
    CASE WHEN a.is_stress=0 AND a.source_type IN ('clip','manual')
         THEN a.clipped_at END
FROM articles a;"#;
pub(super) const INDEXES: &str = r#"CREATE UNIQUE INDEX uq_articles_active_url
    ON articles(canonical_url) WHERE trashed_at IS NULL;
CREATE INDEX idx_articles_trash_time ON articles(trashed_at, id)
    WHERE trashed_at IS NOT NULL AND is_stress=0;
CREATE INDEX idx_articles_trash_url ON articles(canonical_url, trashed_at)
    WHERE trashed_at IS NOT NULL;

CREATE INDEX idx_articles_status_clipped_id
    ON articles(status, clipped_at DESC, id DESC);
CREATE INDEX idx_articles_clipped_id ON articles(clipped_at DESC, id DESC);
CREATE INDEX idx_articles_starred_clipped_id
    ON articles(is_starred, clipped_at DESC, id DESC);
CREATE INDEX idx_articles_is_stress ON articles(is_stress);
CREATE INDEX idx_articles_source_type
    ON articles(source_type, clipped_at DESC, id DESC);
CREATE INDEX idx_visible_cover ON articles(lead_image_hash)
    WHERE is_stress=0 AND trashed_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_media_sha_article
    ON article_media(sha256, article_id);

CREATE TABLE article_media_holds (
    article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
    sha256 TEXT NOT NULL REFERENCES media_assets(sha256) ON DELETE RESTRICT,
    PRIMARY KEY (article_id, sha256)
);
CREATE INDEX idx_media_holds_sha ON article_media_holds(sha256, article_id);"#;
pub(super) const COLUMNS: &str = r#"id,canonical_url,original_url,title,author,site_name,published_at,clipped_at,updated_at,status,source_type,excerpt,content_markdown,content_html,word_count,reading_time_min,tags_json,lead_image_hash,is_starred,scroll_progress,user_edited,is_stress,content_revision,obsidian_article_path,obsidian_notes_path,obsidian_synced_at"#;

fn err(e: rusqlite::Error) -> String {
    e.to_string()
}
fn require(ok: bool, label: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("Schema integrity: {label}"))
    }
}
fn empty(c: &Connection, sql: &str) -> Result<bool, String> {
    c.prepare(sql)
        .and_then(|mut q| q.exists([]))
        .map(|x| !x)
        .map_err(err)
}
pub(super) fn is_new(c: &Connection) -> Result<bool, String> {
    if empty(
        c,
        "SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
    )? {
        return Ok(true);
    }
    require(empty(c,"SELECT 1 FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*'
        AND name NOT IN ('articles','highlights','media_assets','article_media','settings',
          'articles_fts','highlights_fts','feeds','feed_entries','article_pending_media','article_media_order',
          'articles_fts_data','articles_fts_idx','articles_fts_content','articles_fts_docsize','articles_fts_config',
          'highlights_fts_data','highlights_fts_idx','highlights_fts_content','highlights_fts_docsize','highlights_fts_config')")?,
        "unrecognized database objects")?;
    for (table, fields) in [("articles", "id,canonical_url,original_url,title,author,site_name,published_at,clipped_at,updated_at,status,source_type,excerpt,content_markdown,content_html,word_count,reading_time_min,tags_json,lead_image_hash,is_starred,scroll_progress,obsidian_article_path,obsidian_notes_path,obsidian_synced_at"), ("highlights", "id,article_id,quote,prefix,suffix,color,paragraph_index,start_offset,end_offset,note,tags_json,created_at,updated_at")] {
        c.prepare(&format!("SELECT {fields} FROM {table} LIMIT 0"))
            .map_err(err)?;
        require(!empty(c, &format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name='id' AND pk=1"))?, "unknown legacy table")?;
    }
    require(
        empty(
            c,
            "SELECT 1 FROM sqlite_schema WHERE type IN ('view','trigger')",
        )?,
        "unknown dependency",
    )?;
    preflight(c)?;
    Ok(false)
}

// Only existing indexes are required to match. Older releases legitimately
// omitted some indexes. Compare named keys rather than physical column IDs
// because ALTER TABLE appended columns in a different order on older stores.
fn verify_legacy_indexes(c: &Connection, reference: &Connection) -> Result<(), String> {
    reference.execute_batch("
        CREATE INDEX idx_articles_status_clipped_id ON articles(status,clipped_at DESC,id DESC);
        CREATE INDEX idx_articles_clipped_id ON articles(clipped_at DESC,id DESC);
        CREATE INDEX idx_articles_starred_clipped_id ON articles(is_starred,clipped_at DESC,id DESC);
        CREATE INDEX idx_articles_is_stress ON articles(is_stress);
        CREATE INDEX idx_articles_source_type ON articles(source_type,clipped_at DESC,id DESC);
        CREATE INDEX idx_visible_cover ON articles(lead_image_hash) WHERE is_stress=0;
        CREATE INDEX idx_highlights_article ON highlights(article_id,paragraph_index,start_offset);
        CREATE INDEX idx_highlights_created ON highlights(created_at DESC,id DESC);
        CREATE INDEX idx_feeds_enabled_fetched ON feeds(enabled,last_fetched_at);
    ").map_err(err)?;
    let shape = |db: &Connection, name: &str| -> Result<Vec<String>, String> {
        let mut q = db.prepare("SELECT json_array(s.tbl_name,l.[unique],l.partial,x.seqno,x.name,x.[desc],x.coll,x.[key])
            FROM sqlite_schema s JOIN pragma_index_list(s.tbl_name) l ON l.name=s.name
            JOIN pragma_index_xinfo(s.name) x
            WHERE s.type='index' AND s.name=? AND s.sql IS NOT NULL ORDER BY x.seqno").map_err(err)?;
        let rows = q.query_map([name], |r| r.get(0)).map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    };
    let mut q = c
        .prepare("SELECT name,sql FROM sqlite_schema WHERE type='index' AND sql IS NOT NULL")
        .map_err(err)?;
    let mut rows = q.query([]).map_err(err)?;
    while let Some(row) = rows.next().map_err(err)? {
        let name: String = row.get(0).map_err(err)?;
        let expected = shape(reference, &name)?;
        require(
            !expected.is_empty() && shape(c, &name)? == expected,
            "unknown dependency",
        )?;
        // The only supported pre-v4 predicate uses one unquoted integer comparison.
        // Never discard comments or literals when normalizing the SQL suffix.
        if name == "idx_visible_cover" {
            let normalize = |sql: String| {
                sql.split_once(')').map(|(_, suffix)| {
                    suffix
                        .split_ascii_whitespace()
                        .collect::<String>()
                        .to_ascii_lowercase()
                })
            };
            let sql = reference
                .query_row("SELECT sql FROM sqlite_schema WHERE name=?", [&name], |r| {
                    r.get(0)
                })
                .map_err(err)?;
            require(
                normalize(row.get(1).map_err(err)?) == normalize(sql),
                "unknown legacy predicate",
            )?;
        }
    }
    Ok(())
}

// Compare existing objects to a disposable schema before even additive DDL.
// Old versions allow a nullable TEXT PK declaration, never a NULL identity.
fn preflight(c: &Connection) -> Result<(), String> {
    let reference = Connection::open_in_memory().map_err(err)?;
    for ddl in [LEGACY, RSS, COMPAT] {
        reference.execute_batch(ddl).map_err(err)?;
    }
    verify_legacy_indexes(c, &reference)?;
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(err)?;
    let read = |db: &Connection,
                sql: &str,
                table: &str|
     -> Result<std::collections::BTreeSet<String>, String> {
        let mut stmt = db.prepare(sql).map_err(err)?;
        let rows = stmt.query_map([table], |r| r.get(0)).map_err(err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(err)
    };
    let columns = "SELECT json_array(name,upper(type),CASE WHEN name='id' AND pk=1 THEN 1 ELSE [notnull] END,pk,dflt_value,hidden) FROM pragma_table_xinfo(?1)";
    let keys = "SELECT json_array(id,seq,[table],[from],[to],on_update,on_delete,match) FROM pragma_foreign_key_list(?1)";
    let uniques = "SELECT group_concat(i.name,',') FROM pragma_index_list(?1) l JOIN pragma_index_info(l.name) i WHERE l.origin='u' GROUP BY l.name";
    for table in [
        "articles",
        "highlights",
        "settings",
        "media_assets",
        "article_media",
        "feeds",
        "feed_entries",
        "article_pending_media",
        "article_media_order",
        "articles_fts",
        "highlights_fts",
        "articles_fts_data",
        "articles_fts_idx",
        "articles_fts_content",
        "articles_fts_docsize",
        "articles_fts_config",
        "highlights_fts_data",
        "highlights_fts_idx",
        "highlights_fts_content",
        "highlights_fts_docsize",
        "highlights_fts_config",
    ] {
        if let Some((prefix, _)) = table.split_once("_fts_") {
            let parent = format!("{prefix}_fts");
            require(
                read(c, columns, &parent)?.is_empty() == read(c, columns, table)?.is_empty(),
                "incomplete FTS schema",
            )?;
        }
        let actual = read(c, columns, table)?;
        if actual.is_empty() {
            require(
                !(matches!(table, "articles" | "highlights")
                    || version >= 3 && matches!(table, "feeds" | "feed_entries")),
                "missing legacy table",
            )?;
            continue;
        }
        let expected = read(&reference, columns, table)?;
        require(
            actual.is_subset(&expected),
            "unknown legacy columns or constraints",
        )?;
        for missing in expected.difference(&actual) {
            let field = missing.split('"').nth(1).unwrap_or_default();
            require(
                match (table, field) {
                    ("articles", "is_stress" | "user_edited")
                    | ("highlights", "end_paragraph_index") => version < 2,
                    ("articles", "content_revision") => version < 3,
                    ("feeds", "etag_source_url") => true,
                    _ => false,
                },
                "missing required legacy column",
            )?;
        }
        for sql in [keys, uniques] {
            require(
                read(c, sql, table)? == read(&reference, sql, table)?,
                "legacy keys",
            )?;
        }
        if matches!(table, "articles" | "highlights" | "feeds") {
            require(
                empty(c, &format!("SELECT 1 FROM {table} WHERE id IS NULL"))?,
                "NULL identity",
            )?;
        }
        if table.ends_with("_fts") {
            let sql: String = c
                .query_row("SELECT sql FROM sqlite_schema WHERE name=?", [table], |r| {
                    r.get(0)
                })
                .map_err(err)?;
            require(
                sql.to_ascii_lowercase().contains("using fts5"),
                "unknown FTS",
            )?;
        }
    }
    require(
        empty(c, "PRAGMA foreign_key_check")?,
        "Foreign key violation before legacy migration",
    )
}
pub(super) fn checkpoint(_point: &str) {
    #[cfg(test)]
    if std::env::var("KUU_TEST_CRASH_POINT").as_deref() == Ok(_point) {
        std::process::exit(73)
    }
}
pub(super) fn initialize(c: &mut Connection, seed: bool) -> Result<(), String> {
    let tx = c
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    require(is_new(&tx)?, "not empty")?;
    tx.execute_batch(&ARTICLE.replace("articles_v4", "articles"))
        .map_err(err)?;
    tx.execute_batch(LEGACY).map_err(err)?;
    tx.execute_batch(RSS).map_err(err)?;
    tx.execute_batch(COMPAT).map_err(err)?;
    tx.execute_batch(INDEXES).map_err(err)?;
    tx.execute_batch("CREATE INDEX idx_highlights_article ON highlights(article_id,paragraph_index,start_offset);
 CREATE INDEX idx_highlights_created ON highlights(created_at DESC,id DESC);
 CREATE INDEX idx_feeds_enabled_fetched ON feeds(enabled,last_fetched_at)").map_err(err)?;
    checkpoint("schema");
    if seed {
        seed_welcome(&tx)?
    }
    verify(&tx)?;
    tx.pragma_update(None, "user_version", 4).map_err(err)?;
    checkpoint("version");
    tx.commit().map_err(err)?;
    checkpoint("committed");
    Ok(())
}
/// Return whether the verified set contains any inline mapping.
pub(super) fn verify_media(c: &Connection, id: Option<&str>) -> Result<bool, String> {
    use media_refs::{source, Source, INVALID};
    let mut has_inline = false;
    // Relational proof only. No filesystem reads or image decoding on this path.
    if id.is_none() {
        for table in ["articles", "highlights", "feeds"] {
            require(
                empty(c, &format!("SELECT 1 FROM {table} WHERE id IS NULL"))?,
                "NULL identity",
            )?;
        }
    }
    let mut q=c.prepare("WITH refs(a,h,u,is_mapping) AS (
 SELECT article_id,sha256,original_url,1 FROM article_media WHERE (?1 IS NULL OR article_id=?1)
 UNION ALL SELECT id,lead_image_hash,NULL,0 FROM articles WHERE lead_image_hash IS NOT NULL AND (?1 IS NULL OR id=?1)
 UNION ALL SELECT article_id,sha256,NULL,0 FROM article_media_holds WHERE (?1 IS NULL OR article_id=?1))
 SELECT h,u,mime_type,byte_size,width,height,original_rel_path,preview_rel_path,a,is_mapping,sha256
 FROM refs LEFT JOIN media_assets ON sha256=h").map_err(err)?;
    let mut rows = q.query([id]).map_err(err)?;
    while let Some(r) = rows.next().map_err(err)? {
        let sha: String = r.get(0).map_err(err)?;
        let inline = if r.get::<_, bool>(9).map_err(err)? {
            let url: String = r.get(1).map_err(|_| INVALID)?;
            let asset: Option<String> = r.get(10).map_err(err)?;
            (source(&url, asset.as_deref())? == Source::Inline).then_some(url)
        } else {
            None
        };
        let mime: String = r.get(2).map_err(err)?;
        let ext = match mime.as_str() {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            _ => return Err("invalid asset MIME".into()),
        };
        let orig: String = r.get(6).map_err(err)?;
        let prev: String = r.get(7).map_err(err)?;
        require(
            sha.len() == 64
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && (1..=crate::media::MAX_IMAGE_BYTES as i64)
                    .contains(&r.get::<_, i64>(3).map_err(err)?)
                && (0..=crate::media::MAX_IMAGE_DIMENSION as i64)
                    .contains(&r.get::<_, i64>(4).map_err(err)?)
                && (0..=crate::media::MAX_IMAGE_DIMENSION as i64)
                    .contains(&r.get::<_, i64>(5).map_err(err)?)
                && r.get::<_, u64>(4).map_err(err)? * r.get::<_, u64>(5).map_err(err)?
                    <= crate::media::MAX_IMAGE_PIXELS
                && orig == format!("originals/{sha}.{ext}")
                && (prev == orig
                    || prev == format!("previews/{sha}.jpg")
                    || prev == format!("previews/{sha}.png")),
            "invalid asset",
        )?;
        if let Some(u) = inline {
            has_inline = true;
            let article_id: String = r.get(8).map_err(err)?;
            let absent = c
                .query_row("SELECT EXISTS(SELECT 1 FROM article_media_order o JOIN articles a ON a.id=o.article_id AND a.content_revision=o.content_revision WHERE o.article_id=?1 GROUP BY o.article_id HAVING SUM(o.original_url=?2)=0)", params![article_id, u], |r| r.get::<_, bool>(0))
                .map_err(err)?;
            if absent {
                return Err(INVALID.into());
            }
        }
    }
    let mut q = c
        .prepare(
            "SELECT o.position,o.original_url,a.sha256 FROM article_media_order o
        LEFT JOIN article_media m ON m.article_id=o.article_id AND m.original_url=o.original_url
        LEFT JOIN media_assets a ON a.sha256=m.sha256
        WHERE ?1 IS NULL OR o.article_id=?1",
        )
        .map_err(err)?;
    let mut rows = q.query([id]).map_err(err)?;
    while let Some(row) = rows.next().map_err(err)? {
        let pos: i64 = row.get(0).map_err(err)?;
        let url: String = row.get(1).map_err(err)?;
        let mapped: Option<String> = row.get(2).map_err(err)?;
        if pos < 0 {
            return Err(INVALID.into());
        }
        source(&url, mapped.as_deref())?;
    }
    Ok(has_inline)
}
fn fts(c: &Connection) -> Result<(), String> {
    for (a, b) in [
        (
            "rowid,id FROM articles",
            "rowid,article_id FROM articles_fts",
        ),
        (
            "rowid,id,article_id FROM highlights",
            "rowid,highlight_id,article_id FROM highlights_fts",
        ),
    ] {
        for (x, y) in [(a, b), (b, a)] {
            require(
                empty(c, &format!("SELECT {x} EXCEPT SELECT {y}"))?,
                "FTS identity",
            )?
        }
    }
    Ok(())
}
const CHILDREN: [&str; 5] = [
    "highlights",
    "article_media",
    "feed_entries",
    "article_pending_media",
    "article_media_order",
];
pub(super) fn verify(c: &Connection) -> Result<(), String> {
    for table in CHILDREN.into_iter().chain(["article_media_holds"]) {
        require(!empty(c, &format!("SELECT 1 FROM pragma_foreign_key_list('{table}') WHERE [table]='articles' AND [from]='article_id' AND [to]='id' AND on_delete='CASCADE'"))?, "article FK")?;
    }
    require(
        empty(c, "PRAGMA foreign_key_check")?,
        "Foreign key violation",
    )?;
    fts(c)?;
    verify_media(c, None)?;
    require(
        c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .map_err(err)?
            == "ok",
        "integrity_check",
    )
}
pub(super) fn children(c: &Connection) -> Result<Vec<Vec<u8>>, String> {
    use sha2::{Digest, Sha256};
    [
        "highlights",
        "article_media",
        "feed_entries",
        "article_pending_media",
        "article_media_order",
        "media_assets",
        "articles_fts",
        "highlights_fts",
    ]
    .into_iter()
    .map(|t| {
        let mut hash = Sha256::new();
        let mut stmt = c
            .prepare(&format!("SELECT rowid,* FROM {t} ORDER BY rowid"))
            .map_err(err)?;
        let n = stmt.column_count();
        let mut rows = stmt.query([]).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            for i in 0..n {
                use rusqlite::types::ValueRef::*;
                let value = row.get_ref(i).map_err(err)?;
                hash.update([value.data_type() as u8]);
                match value {
                    Null => (),
                    Integer(v) => hash.update(v.to_be_bytes()),
                    Real(v) => hash.update(v.to_bits().to_be_bytes()),
                    Text(v) | Blob(v) => {
                        hash.update(v.len().to_be_bytes());
                        hash.update(v)
                    }
                }
            }
        }
        Ok(hash.finalize().to_vec())
    })
    .collect()
}
pub(super) fn upgrade(c: &mut Connection) -> Result<(), String> {
    require(c.is_autocommit(), "migration inside transaction")?;
    c.pragma_update(None, "foreign_keys", false).map_err(err)?;
    let result = (|| {
        require(
            c.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
                .map_err(err)?
                == 0,
            "FK still enabled",
        )?;
        let tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(err)?;
        require(
            tx.query_row(
                "SELECT count(*) FROM pragma_table_xinfo('articles')",
                [],
                |r| r.get::<_, usize>(0),
            )
            .map_err(err)?
                == COLUMNS.split(',').count(),
            "unknown columns",
        )?;
        fts(&tx)?;
        let before = children(&tx)?;
        tx.execute_batch(ARTICLE).map_err(err)?;
        checkpoint("create");
        tx.execute(COPY, [Utc::now().timestamp_millis()])
            .map_err(err)?;
        checkpoint("copy");
        // Compare storage classes as well as values; avoid materialising both tables in memory.
        let cols = COLUMNS
            .split(',')
            .map(|col| format!("typeof(a.{col})!=typeof(b.{col}) OR a.{col} IS NOT b.{col}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        require(
            empty(&tx, &format!("SELECT 1 FROM articles a LEFT JOIN articles_v4 b ON a.rowid=b.rowid WHERE b.rowid IS NULL OR {cols}"))? && empty(&tx, "SELECT rowid FROM articles_v4 EXCEPT SELECT rowid FROM articles")?,
            "article copy",
        )?;
        tx.execute_batch("DROP TABLE articles").map_err(err)?;
        checkpoint("drop");
        tx.execute_batch("ALTER TABLE articles_v4 RENAME TO articles")
            .map_err(err)?;
        checkpoint("rename");
        tx.execute_batch(INDEXES).map_err(err)?;
        checkpoint("indexes");
        require(before == children(&tx)?, "dependent rows changed")?;
        verify(&tx)?;
        tx.pragma_update(None, "user_version", 4).map_err(err)?;
        tx.commit().map_err(err)
    })();
    c.pragma_update(None, "foreign_keys", true).map_err(err)?;
    require(
        c.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
            .map_err(err)?
            == 1,
        "FK restoration",
    )?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn legacy(path: &Path) -> Connection {
        let c = Connection::open(path.join("kuu.sqlite")).unwrap();
        for s in [LEGACY, RSS, COMPAT] {
            c.execute_batch(s).unwrap()
        }
        c.execute_batch("PRAGMA user_version=3;
 INSERT INTO articles(rowid,id,canonical_url,original_url,title,clipped_at,updated_at,status,source_type,content_markdown)
 VALUES(1,'one','u','u','一',1,1,'trash','rss','甲'),(108,'two','v','v','二',2,2,'library','rss','乙');
 INSERT INTO articles_fts(rowid,article_id,title_tokens) SELECT rowid,id,'sentinel' FROM articles;
 INSERT INTO highlights(id,article_id,quote,created_at,updated_at) VALUES('h','two','乙',1,1);
 INSERT INTO highlights_fts(rowid,highlight_id,article_id) SELECT rowid,id,article_id FROM highlights;
 INSERT INTO feeds(id,url,canonical_feed_url,title,created_at,updated_at) VALUES('f','u','u','F',1,1);
 INSERT INTO feed_entries VALUES('f','g','two',NULL,1);
 INSERT INTO article_media_order VALUES('two',1,0,'https://example.org/a');
 INSERT INTO article_pending_media(article_id,content_revision,original_url,created_at) VALUES('two',1,'https://example.org/a',0);
 INSERT INTO media_assets(sha256,original_url,mime_type,byte_size,original_rel_path,preview_rel_path,created_at)
 SELECT s,'https://example.org/b','image/png',1,'originals/'||s||'.png','originals/'||s||'.png',1 FROM (SELECT lower(hex(zeroblob(32))) s);
 INSERT INTO article_media SELECT 'two',original_url,sha256 FROM media_assets;").unwrap();
        c
    }
    #[test]
    fn sparse_v3_and_crash_recovery() {
        if let Ok(path) = std::env::var("KUU_TEST_CHILD_DIR") {
            Database::open(Path::new(&path)).unwrap();
            return;
        }
        for point in [
            "v3",
            "schema",
            "seed",
            "version",
            "committed",
            "create",
            "copy",
            "drop",
            "rename",
            "indexes",
        ] {
            let t = tempfile::tempdir().unwrap();
            let path = t.path();
            let old = matches!(
                point,
                "v3" | "create" | "copy" | "drop" | "rename" | "indexes"
            );
            let before = old.then(|| {
                let c = legacy(path);
                if point == "v3" {
                    c.pragma_update(None, "user_version", 2).unwrap();
                }
                children(&c).unwrap()
            });
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "db::schema::tests::sparse_v3_and_crash_recovery"])
                .env("KUU_TEST_CHILD_DIR", path)
                .env("KUU_TEST_CRASH_POINT", point)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(73));
            let c = Connection::open(path.join("kuu.sqlite")).unwrap();
            assert_eq!(
                c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                if old {
                    3
                } else if point == "committed" {
                    4
                } else {
                    0
                }
            );
            drop(Database::open(path).unwrap());
            verify(&c).unwrap();
            if let Some(b) = before {
                assert_eq!(b, children(&c).unwrap());
                assert!(empty(&c, "SELECT 1 FROM articles WHERE (rowid=1 AND (trashed_at IS NULL OR trash_generation!=0)) OR (rowid=108 AND media_pinned_at IS NULL)").unwrap())
            } else {
                assert_eq!(
                    c.query_row("SELECT count(*) FROM articles", [], |r| r.get::<_, i64>(0))
                        .unwrap(),
                    1
                )
            }
        }
    }
    #[test]
    fn valid_legacy_index_definitions_survive_preflight() {
        let t = tempfile::tempdir().unwrap();
        let mut db = legacy(t.path());
        db.execute_batch(
            "CREATE INDEX idx_visible_cover ON articles(lead_image_hash)
            where is_stress = 0;
            CREATE INDEX idx_highlights_created ON highlights(created_at DESC, id DESC);",
        )
        .unwrap();
        run_migrations(&mut db).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            4
        );
        assert!(empty(
            &db,
            "SELECT 1 FROM articles_fts WHERE title_tokens!='sentinel'"
        )
        .unwrap());
    }

    #[test]
    fn version_zero_refuses_unknown_objects_before_any_write() {
        for ddl in [
            "CREATE TABLE sqliteX(bad)",
            "CREATE UNIQUE INDEX alien ON highlights(note)",
            "CREATE UNIQUE INDEX idx_visible_cover ON highlights(note)",
            "CREATE INDEX idx_highlights_created ON highlights(note)",
            "CREATE UNIQUE INDEX idx_highlights_created ON highlights(created_at DESC,id DESC)",
            "CREATE INDEX idx_highlights_created ON highlights(created_at ASC,id DESC)",
            "CREATE INDEX idx_highlights_created ON highlights(id DESC,created_at DESC)",
            "CREATE INDEX idx_visible_cover ON articles(lead_image_hash) WHERE is_stress=1",
            "ALTER TABLE articles_fts_content ADD COLUMN surprise TEXT",
            "ALTER TABLE articles ADD COLUMN foreign_value TEXT",
            "ALTER TABLE highlights ADD COLUMN extra TEXT",
            "ALTER TABLE article_media ADD COLUMN parent TEXT REFERENCES feeds(id)",
            "DROP TABLE article_media; CREATE TABLE article_media(article_id TEXT NOT NULL,original_url TEXT NOT NULL,sha256 TEXT NOT NULL,PRIMARY KEY(article_id,original_url))",
        ] {
            let t = tempfile::tempdir().unwrap();
            let mut db = legacy(t.path());
            db.execute_batch("PRAGMA user_version=0;UPDATE highlights SET end_paragraph_index=0,paragraph_index=8").unwrap();
            db.execute_batch(ddl).unwrap();
            let n = db.total_changes();
            assert!(run_migrations(&mut db).is_err(), "{ddl}");
            assert_eq!(db.total_changes(), n);
            assert_eq!(
                db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert!(empty(
                &db,
                "SELECT 1 FROM articles_fts WHERE title_tokens!='sentinel'"
            )
            .unwrap());
        }
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE sqliteX(x)").unwrap();
        assert!(run_migrations(&mut db).is_err());
        assert!(empty(&db, "SELECT 1 FROM sqlite_schema WHERE name='articles'").unwrap());
    }
    #[test]
    fn unproven_cover_blocks_all_disk_cleanup() {
        for fault in [
            "cover",
            "null",
            "port",
            "encoded",
            "negative",
            "scheme",
            "malformed",
        ] {
            check_broken_reference(fault);
        }
    }
    #[test]
    fn legacy_remote_space_survives_migration_gc_export_and_backup() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path();
        let c = legacy(path);
        let url = "https://cdn.example.org/images/my photo.jpg";
        let body = format!("乙\n\n![图](<{url}>)");
        let media = path.join("media");
        let image = generate_synthetic_stress_image(&media, 7).unwrap();
        c.execute_batch("DELETE FROM article_pending_media; DELETE FROM article_media; DELETE FROM media_assets;")?;
        c.execute(
            "INSERT INTO media_assets(sha256,original_url,mime_type,byte_size,width,height,original_rel_path,preview_rel_path,created_at)
             VALUES(?,?,?,?,?,?,?,?,1)",
            params![image.sha256, url, image.mime_type, image.byte_size, image.width,
                    image.height, image.original_rel_path, image.preview_rel_path],
        )?;
        c.execute(
            "INSERT INTO article_media VALUES('two',?,?)",
            params![url, image.sha256],
        )?;
        c.execute("UPDATE article_media_order SET original_url=?", [url])?;
        c.execute(
            "UPDATE articles SET content_markdown=? WHERE id='two'",
            [&body],
        )?;

        let calls = GC_CALLS.get();
        let db = Database::open(path).unwrap();
        assert_eq!(
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            4
        );
        assert_eq!(GC_CALLS.get(), calls + 1);
        assert!(media.join(&image.original_rel_path).is_file());
        let md = export::markdown(&db, path, "two", 0, 1)?;
        assert!(std::fs::read_to_string(export::resolve(&md.artifact_id)?)?.contains(&body));
        let copy = export::resolve(&backup::backup(&db, path)?.artifact_id)?;
        assert!(copy.join("media").join(&image.original_rel_path).is_file());
        let restored =
            Connection::open_with_flags(copy.join("kuu.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        for conn in [&c, &restored] {
            let row: (String, String, String) = conn.query_row(
                "SELECT a.content_markdown,m.original_url,o.original_url FROM articles a
                 JOIN article_media m ON m.article_id=a.id JOIN article_media_order o ON o.article_id=a.id
                 WHERE a.id='two' AND m.sha256=?",
                [&image.sha256], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(row, (body.clone(), url.to_owned(), url.to_owned()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn clip_and_persisted_remote_sources_share_one_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(tmp.path()).unwrap();
        let good = "https://cdn.example.org/my photo.jpg?q=two words";
        let urls = [
            good,
            "https://notes.kuu.local/123",
            "https://notes%2Ekuu.local/123",
            "https://kuu%2Dinline.invalid/sha256/abc",
            "https://kuu%2Dinline.invalid:bad/sha256/abc",
            "https://cdn.example.org:bad/x",
            "https://[broken",
            "file:///tmp/x",
            "https:///example.org/x",
            "https://cdn.example.org/a\tb",
        ];
        let images: Vec<_> = urls
            .iter()
            .map(|url| serde_json::json!({"originalUrl":url}))
            .collect();
        let payload = serde_json::from_value(serde_json::json!({
            "url":"https://example.org/clip", "title":"剪存", "contentMarkdown":"正文", "images":images
        })).unwrap();
        let clip = db.upsert_clip(ClipOrigin::Browser, payload).await.unwrap();
        assert_eq!(clip.queue_urls, [good]);
        let mut image = generate_synthetic_stress_image(db.media_root(), 9).unwrap();
        for url in urls {
            assert_eq!(
                media_refs::source(url, Some(&image.sha256)).is_ok(),
                url == good,
                "{url}"
            );
        }
        let inline = format!("https://kuu-inline.invalid/sha256/{}", image.sha256);
        assert!(matches!(
            media_refs::source(&inline, Some(&image.sha256)),
            Ok(media_refs::Source::Inline)
        ));
        for alias in [
            inline.replace("kuu-", "kuu%2D"),
            inline.replace(".invalid/", ".invalid:443/"),
            format!("{inline} "),
            format!("{inline}\t"),
        ] {
            assert!(media_refs::source(&alias, Some(&image.sha256)).is_err());
        }
        image.original_url = good.to_owned();
        let id = clip.article.summary.id;
        assert!(db
            .attach_media_to_article(id.clone(), 1, image)
            .await
            .unwrap());
        let c = Connection::open(&db.inner.db_path).unwrap();
        verify_media(&c, Some(&id)).unwrap();
        assert_eq!(
            media_refs::refs(&c, &id, 1, "正文").unwrap().mappings[0].0,
            good
        );
    }

    #[test]
    fn invalid_mapping_alone_blocks_migration_replacement_and_startup_gc() {
        for fault in ["mapping-encoded", "mapping-scheme", "mapping-malformed"] {
            check_broken_reference(fault);
        }
    }
    fn check_broken_reference(fault: &str) {
        for old in [true, false] {
            let t = tempfile::tempdir().unwrap();
            let path = t.path();
            let c = legacy(path);
            if !old {
                drop(Database::open(path).unwrap())
            }
            let sha = "e".repeat(64);
            match fault {
                "mapping-encoded" => c.execute_batch("UPDATE article_media SET original_url='https://kuu%2Dinline.invalid:bad/sha256/'||sha256").unwrap(),
                "mapping-scheme" => c.execute_batch("UPDATE article_media SET original_url='file:///tmp/x'").unwrap(),
                "mapping-malformed" => c.execute_batch("UPDATE article_media SET original_url='https://[broken'").unwrap(),
                "encoded" => c.execute_batch(&format!("UPDATE article_media_order SET original_url='https://kuu%2Dinline.invalid:bad/sha256/{sha}'")).unwrap(),
                "negative" => c.execute_batch("UPDATE article_media_order SET position=-1").unwrap(),
                "scheme" => c.execute_batch("UPDATE article_media_order SET original_url='file:///tmp/x'").unwrap(),
                "malformed" => c.execute_batch("UPDATE article_media_order SET original_url='https://[bad'").unwrap(),
                "port" => c.execute_batch("UPDATE article_media_order SET original_url='https://kuu-inline.invalid:bad/sha256/abc'").unwrap(),
                "null" => {
                    // Reproduce the nullable PK of pre-review schemas in this fixture only.
                    c.execute_batch("PRAGMA writable_schema=ON; UPDATE sqlite_schema SET sql=replace(sql,'id TEXT PRIMARY KEY NOT NULL','id TEXT PRIMARY KEY') WHERE name='articles'; PRAGMA writable_schema=RESET;").unwrap();
                    c.execute("INSERT INTO articles(id,canonical_url,original_url,title,clipped_at,updated_at,content_markdown,lead_image_hash) VALUES(NULL,'x','x','x',0,0,'',?)", [&sha]).unwrap();
                }
                _ => {
                    c.execute(
                        "UPDATE articles SET lead_image_hash=?1 WHERE id='two'",
                        [&sha],
                    )
                    .unwrap();
                }
            }
            let dir = path.join("media/originals");
            std::fs::create_dir_all(&dir).unwrap();
            let files = [
                dir.join(format!("{sha}.jpg")),
                dir.join(format!("{}.png", "c".repeat(64))),
                dir.join(format!(".{}.tmp", Uuid::new_v4())),
            ];
            for file in &files {
                std::fs::write(file, b"x").unwrap()
            }
            if fault.starts_with("mapping-") {
                assert!(!empty(&c, "SELECT 1 FROM article_media_order WHERE article_id='two' AND position=0 AND original_url='https://example.org/a'").unwrap());
                if !old {
                    assert!(media_refs::hold_replaced(&c, "two", 1, true, &[])
                        .unwrap_err()
                        .starts_with("InlineReferenceUnverified"));
                    assert!(empty(&c, "SELECT 1 FROM article_media_holds").unwrap());
                }
            }
            let before = GC_CALLS.get();
            assert_eq!(Database::open(path).is_err(), old);
            assert_eq!(GC_CALLS.get(), before);
            assert_eq!(
                c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                if old { 3 } else { 4 }
            );
            assert!(files.iter().all(|p| p.exists()));
        }
    }
    #[test]
    fn v4_protection_evidence_and_reverse_consistency() {
        let dir = tempfile::tempdir().unwrap();
        let c = legacy(dir.path());
        c.execute_batch("WITH RECURSIVE n(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<7)
         INSERT INTO articles(id,canonical_url,original_url,title,clipped_at,updated_at,status,source_type,is_starred,user_edited,is_stress,content_markdown)
         SELECT 'id'||i,'url'||i,'u','t',7,8,CASE i WHEN 3 THEN 'archive' ELSE 'inbox' END,
         CASE i WHEN 1 THEN 'manual' WHEN 2 THEN 'clip' ELSE 'rss' END,i>=6,i=4,i=7,'md' FROM n;
         INSERT INTO articles_fts(rowid,article_id) SELECT rowid,id FROM articles WHERE id LIKE 'id%'").unwrap();
        drop(Database::open(dir.path()).unwrap());
        for i in 1..=7 {
            let (pinned, frozen): (bool, bool) = c
                .query_row("SELECT media_pinned_at IS NOT NULL,clip_frozen_at IS NOT NULL FROM articles WHERE id=?", [format!("id{i}")], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!((pinned, frozen), (!matches!(i, 5 | 7), i <= 2));
        }
        for sql in [
            "UPDATE article_media SET original_url='https://kuu-inline.invalid/sha256/'||sha256",
            "UPDATE article_media_order SET original_url='https://kuu-inline.invalid/sha256/no'",
            "UPDATE media_assets SET original_rel_path='../escape'",
            "INSERT INTO article_media_holds VALUES('one','missing')",
        ] {
            c.execute_batch("PRAGMA foreign_keys=OFF; SAVEPOINT broken")
                .unwrap();
            c.execute_batch(sql).unwrap();
            assert!(verify_media(&c, None).is_err());
            c.execute_batch("ROLLBACK TO broken; RELEASE broken")
                .unwrap();
        }
    }
    #[test]
    fn unknown_drift_lock_and_future_refused() {
        for sql in [
            "DELETE FROM articles_fts",
            "DELETE FROM highlights_fts",
            "PRAGMA user_version=5",
            "ALTER TABLE articles ADD COLUMN x",
            "UPDATE article_media SET original_url='https://kuu-inline.invalid/sha256/bad'",
        ] {
            let t = tempfile::tempdir().unwrap();
            let c = legacy(t.path());
            c.execute_batch(sql).unwrap();
            assert!(Database::open(t.path()).is_err());
            assert!(empty(&c, "SELECT 1 FROM sqlite_schema WHERE name='articles_v4'").unwrap());
        }
        let t = tempfile::tempdir().unwrap();
        let _c = legacy(t.path());
        let (lock, _) = acquire_process_lock(t.path()).unwrap();
        lock.lock_shared().unwrap();
        assert!(Database::open(t.path()).is_err());
        let t = tempfile::tempdir().unwrap();
        let mut c = Connection::open(t.path().join("kuu.sqlite")).unwrap();
        c.execute_batch("CREATE TABLE unknown(x)").unwrap();
        assert!(run_migrations(&mut c).is_err());
    }
}
