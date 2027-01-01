use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DAY: i64 = 86_400_000;
fn err(e: rusqlite::Error) -> String {
    e.to_string()
}
fn now() -> i64 {
    Utc::now().timestamp_millis()
}
fn write(c: &mut Connection) -> Result<rusqlite::Transaction<'_>, String> {
    c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)
}
pub(super) fn check_generation(c: &Connection, id: &str, g: i64) -> Result<(), String> {
    let actual = c
        .query_row("SELECT trash_generation FROM articles WHERE id=? AND is_stress=0", [id], |r| r.get::<_, i64>(0))
        .optional()
        .map_err(err)?;
    if actual.is_some_and(|v| v != g) {
        return Err("StaleGeneration".into());
    }
    Ok(())
}
pub(super) fn active(c: &Connection, id: &str, g: i64) -> Result<(), String> {
    check_generation(c, id, g)?;
    if !c
        .query_row("SELECT EXISTS(SELECT 1 FROM articles WHERE id=? AND is_stress=0 AND trashed_at IS NULL)", [id], |r| r.get::<_, bool>(0))
        .map_err(err)?
    {
        return Err("ArticleUnavailable".into());
    }
    Ok(())
}
pub(super) fn check_highlight(c: &Connection, id: &str, g: i64) -> Result<bool, String> {
    if let Some(parent) = c
        .query_row("SELECT h.article_id FROM highlights h JOIN articles a ON a.id=h.article_id WHERE h.id=? AND a.is_stress=0", [id], |r| r.get::<_, String>(0))
        .optional()
        .map_err(err)?
    {
        active(c, &parent, g)?;
        return Ok(true);
    }
    Ok(false)
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrashItem {
    pub id: String,
    pub title: String,
    pub site: Option<String>,
    pub trashed_at: Option<i64>,
    #[serde(with = "crate::models::generation")]
    pub trash_generation: i64,
    pub highlights: usize,
    pub notes: usize,
    pub subscribed: bool,
    pub confirmation: String,
}
fn preview(c: &Connection, id: &str) -> Result<Option<TrashItem>, String> {
    let item = c
        .query_row("SELECT id,title,site_name,trashed_at,trash_generation,EXISTS(SELECT 1 FROM feed_entries WHERE article_id=a.id),content_revision,rowid FROM articles a WHERE id=? AND is_stress=0", [id], |r| {
            Ok((
                TrashItem {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    site: r.get(2)?,
                    trashed_at: r.get(3)?,
                    trash_generation: r.get(4)?,
                    subscribed: r.get(5)?,
                    highlights: 0,
                    notes: 0,
                    confirmation: String::new(),
                },
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })
        .optional()
        .map_err(err)?;
    let Some((mut item, rev, rowid)) = item else {
        return Ok(None);
    };
    if untitled(&item.title) {
        item.title = first_sentence(&read_prefix(c, rowid).unwrap_or_default());
        if item.title.is_empty() {
            item.title = "无标题文章".into()
        }
    }
    let mut digest = Sha256::new();
    digest.update(rev.to_be_bytes());
    let mut stmt = c.prepare("SELECT id,updated_at,note,color,tags_json FROM highlights WHERE article_id=? ORDER BY id").map_err(err)?;
    let mut rows = stmt.query([id]).map_err(err)?;
    while let Some(r) = rows.next().map_err(err)? {
        let note: String = r.get(2).map_err(err)?;
        item.highlights += 1;
        item.notes += usize::from(!note.trim().is_empty());
        digest.update(Sha256::digest(r.get::<_, String>(0).map_err(err)?));
        digest.update(r.get::<_, i64>(1).map_err(err)?.to_be_bytes());
        digest.update(Sha256::digest(note));
        digest.update(Sha256::digest(r.get::<_, String>(3).map_err(err)?));
        digest.update(Sha256::digest(r.get::<_, String>(4).map_err(err)?));
    }
    item.confirmation = hex::encode(digest.finalize());
    Ok(Some(item))
}
fn remove(tx: &Connection, item: &TrashItem) -> Result<(), String> {
    let id = &item.id;
    let mut q = tx.prepare("SELECT sha256 FROM article_media WHERE article_id=?1 UNION SELECT sha256 FROM article_media_holds WHERE article_id=?1 UNION SELECT lead_image_hash FROM articles WHERE id=?1 AND lead_image_hash IS NOT NULL").map_err(err)?;
    let shas = q
        .query_map([id], |r| r.get::<_, String>(0))
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let h=tx.execute("DELETE FROM highlights_fts WHERE rowid IN (SELECT rowid FROM highlights WHERE article_id=?1)
        AND article_id=?1 AND EXISTS(SELECT 1 FROM highlights h WHERE h.rowid=highlights_fts.rowid AND h.id=highlights_fts.highlight_id AND h.article_id=highlights_fts.article_id)",[id]).map_err(err)?;
    let a = tx.execute("DELETE FROM articles_fts WHERE article_id=?1 AND rowid=(SELECT rowid FROM articles WHERE id=?1)", [id]).map_err(err)?;
    if a != 1
        || h != item.highlights
        || tx
            .execute(
                "DELETE FROM articles WHERE id=? AND is_stress=0 AND trashed_at=? AND trash_generation=?",
                params![id, item.trashed_at, item.trash_generation],
            )
            .map_err(err)?
            != 1
    {
        return Err("TrashChanged".into());
    }
    for sha in shas {
        tx.execute("DELETE FROM media_assets WHERE sha256=?1 AND NOT EXISTS(SELECT 1 FROM article_media WHERE sha256=?1) AND NOT EXISTS(SELECT 1 FROM article_media_holds WHERE sha256=?1) AND NOT EXISTS(SELECT 1 FROM articles WHERE lead_image_hash=?1)", [sha]).map_err(err)?;
    }
    Ok(())
}
impl Database {
    pub async fn delete_preview(&self, id: String, g: i64) -> Result<TrashItem, String> {
        self.run_read(move |c| {
            let t = c.unchecked_transaction().map_err(err)?;
            active(&t, &id, g)?;
            preview(&t, &id)?.ok_or("ArticleUnavailable".into())
        })
        .await
    }
    pub async fn trash_page(
        &self,
        cursor: Option<(i64, String)>,
        due: Option<i64>,
    ) -> Result<Vec<TrashItem>, String> {
        self.run_read(move |c| {
            let tx = c.unchecked_transaction().map_err(err)?;
            let (at,key) = cursor.unwrap_or((i64::MAX,String::new()));
            let mut q = tx.prepare("SELECT id FROM articles WHERE is_stress=0 AND trashed_at IS NOT NULL
              AND (trashed_at,id)<(?1,?2) AND (?3 IS NULL OR (trash_generation>0 AND trashed_at<=?3))
              ORDER BY trashed_at DESC,id DESC LIMIT 50").map_err(err)?;
            let ids=q.query_map(params![at,key,due],|r|r.get::<_,String>(0)).map_err(err)?;
            ids.map(|id|preview(&tx,&id.map_err(err)?)?.ok_or("TrashChanged".into())).collect()
        }).await
    }
    pub async fn delete_article(&self, expected: TrashItem) -> Result<TrashItem, String> {
        self.run_write(move |c| {
            let tx = write(c)?;
            let id = &expected.id;
            let g = expected.trash_generation;
            let cur = preview(&tx, id)?.ok_or("ArticleUnavailable")?;
            if cur.trashed_at.is_some()
                && Some(cur.trash_generation) == g.checked_add(1)
                && expected.trashed_at.is_none()
            {
                return Ok(cur);
            }
            active(&tx, id, g)?;
            if cur != expected {
                return Err("TrashChanged".into());
            }
            let next = g.checked_add(1).ok_or("GenerationOverflow")?;
            let changed = tx
                .execute(
                    "UPDATE articles SET trashed_at=?,trash_generation=?
                 WHERE id=? AND trashed_at IS NULL AND is_stress=0 AND trash_generation=?",
                    params![now(), next, id, g],
                )
                .map_err(err)?;
            if changed != 1 {
                return Err("TrashChanged".into());
            }
            let out = preview(&tx, id)?.ok_or("TrashChanged")?;
            tx.commit().map_err(err)?;
            Ok(out)
        })
        .await
    }
    pub async fn restore(&self, id: String, g: i64) -> Result<(), String> {
        self.run_write(move |c|{
            let tx=write(c)?;
            check_generation(&tx,&id,g)?;
            let conflict=tx.query_row(
                "SELECT a.is_stress FROM articles t JOIN articles a ON a.canonical_url=t.canonical_url
                 WHERE t.id=? AND t.is_stress=0 AND t.trashed_at IS NOT NULL AND a.trashed_at IS NULL",
                [&id],|r|r.get::<_,bool>(0)).optional().map_err(err)?;
            if let Some(hidden)=conflict{
                return Err(if hidden{"暂时无法还原"}else{"RestoreConflict"}.into())
            }
            // The writer reservation covers both uniqueness check and restore.
            let changed=tx.execute(
                "UPDATE articles SET trashed_at=NULL,status=CASE WHEN status='trash' THEN 'inbox' ELSE status END
                 WHERE id=? AND trash_generation=? AND is_stress=0 AND trashed_at IS NOT NULL",
                params![id,g]).map_err(err)?;
            if changed!=1{return Err("ArticleUnavailable".into())}
            tx.commit().map_err(err)
        }).await
    }
    pub async fn purge(&self, items: Vec<TrashItem>, auto: bool) -> Result<usize, String> {
        self.purge_at(items, auto, now).await
    }
    async fn purge_at(
        &self,
        items: Vec<TrashItem>,
        auto: bool,
        clock: fn() -> i64,
    ) -> Result<usize, String> {
        if items.len() > 50 {
            return Err("TrashBatchLimit".into());
        }
        self.run_write(move |c| {
            let tx = write(c)?;
            let mut n = 0;
            let cutoff = clock().saturating_sub(DAY);
            for target in items {
                let Some(at) = target.trashed_at else {
                    return Err("ArticleUnavailable".into());
                };
                if auto && (target.trash_generation == 0 || at > cutoff) {
                    continue;
                }
                if preview(&tx, &target.id)?.as_ref() != Some(&target) {
                    continue;
                }
                remove(&tx, &target)?;
                n += 1;
            }
            tx.commit().map_err(err)?;
            Ok(n)
        })
        .await
    }
    pub async fn cleanup_trash(&self) -> Result<usize, String> {
        let mut n = 0;
        loop {
            let batch = self.trash_page(None, Some(now() - DAY)).await?;
            if batch.is_empty() {
                break;
            }
            let deleted = self.purge(batch, true).await?;
            n += deleted;
            if deleted == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(n)
    }
    pub async fn metadata(&self, id: String) -> Result<Option<serde_json::Value>, String> {
        self.run_read(move|c|c.query_row("SELECT trash_generation,content_revision,clip_frozen_at,author,tags_json,site_name,published_at,media_pinned_at FROM articles WHERE id=? AND is_stress=0 AND trashed_at IS NULL",[id],|r|Ok(serde_json::json!({"trashGeneration":r.get::<_,i64>(0)?.to_string(),"contentRevision":r.get::<_,i64>(1)?,"mediaPinnedAt":r.get::<_,Option<i64>>(7)?,"clipFrozenAt":r.get::<_,Option<i64>>(2)?,"author":r.get::<_,Option<String>>(3)?,"tags":serde_json::from_str::<Vec<String>>(&r.get::<_,String>(4)?).unwrap_or_default(),"siteName":r.get::<_,Option<String>>(5)?,"publishedAt":r.get::<_,Option<String>>(6)?}))).optional().map_err(err)).await
    }
}

#[cfg(test)]
#[tokio::test]
async fn exact_expiry_and_shared_file_lifetime() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path()).unwrap();
    let id = db.list_articles(Default::default()).await.unwrap().items[0]
        .id
        .clone();
    let image = generate_synthetic_stress_image(db.media_root(), 42).unwrap();
    let path = db.media_root().join(&image.original_rel_path);
    let sha = image.sha256.clone();
    db.attach_media_to_article(id.clone(), 1, image)
        .await
        .unwrap();
    db.delete_article(db.delete_preview(id.clone(), 0).await.unwrap())
        .await
        .unwrap();
    drop(db);
    let db = Database::open(dir.path()).unwrap();
    assert!(path.exists());
    assert!(!db.can_read_media(sha.clone()).await.unwrap());
    db.restore(id.clone(), 1).await.unwrap();
    assert!(db.can_read_media(sha).await.unwrap());
    db.delete_article(db.delete_preview(id, 1).await.unwrap())
        .await
        .unwrap();
    let c = Connection::open(&db.inner.db_path).unwrap();
    c.execute("UPDATE articles SET trashed_at=100", []).unwrap();
    let batch = db.trash_page(None, None).await.unwrap();
    assert_eq!(
        db.purge_at(batch.clone(), true, || DAY + 99).await.unwrap(),
        0
    );
    let other = Database::open(dir.path()).unwrap();
    let (one, two) = tokio::join!(
        db.purge_at(batch.clone(), true, || DAY + 100),
        other.purge_at(batch, true, || DAY + 100)
    );
    assert_eq!(one.unwrap() + two.unwrap(), 1);
    assert!(path.exists());
    schema::verify(&c).unwrap();
    assert!(!c
        .prepare("SELECT 1 FROM media_assets")
        .unwrap()
        .exists([])
        .unwrap());
}
