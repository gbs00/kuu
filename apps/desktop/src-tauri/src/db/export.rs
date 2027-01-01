use super::media_refs::{refs, Asset};
use super::*;
use anyhow::{ensure, Result};
use std::fs;
use std::io::Write;
use std::sync::LazyLock;
#[cfg(target_os = "macos")]
use std::{
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
};

/// A backend-issued capability. Never accept a destination path from the WebView.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub artifact_id: String,
    pub name: String,
}
struct Published {
    path: PathBuf,
    identity: fs::Metadata,
    parent: fs::Metadata,
}
static OUTPUTS: LazyLock<Mutex<HashMap<String, Published>>> = LazyLock::new(Default::default);
pub(super) fn same(path: &Path, expected: &fs::Metadata) -> bool {
    let Ok(m) = path.symlink_metadata() else {
        return false;
    };
    if m.is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.dev() == expected.dev() && m.ino() == expected.ino()
    }
    #[cfg(not(unix))]
    {
        m.created().ok() == expected.created().ok() && m.len() == expected.len()
    }
}
pub(crate) fn resolve(id: &str) -> Result<PathBuf> {
    let outputs = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    let p = outputs
        .get(id)
        .ok_or_else(|| anyhow::anyhow!("未知导出记录"))?;
    let parent = p.path.parent().unwrap();
    ensure!(
        same(&p.path, &p.identity) && same(parent, &p.parent) && parent.canonicalize()? == parent,
        "文件已移动"
    );
    Ok(p.path.clone())
}

pub(super) struct Dir {
    pub path: PathBuf,
    fd: File,
}
impl Dir {
    fn root(path: &Path) -> Result<Self> {
        ensure!(path.is_dir() && !path.is_symlink(), "下载目录不可用");
        let path = path.canonicalize()?;
        let mut o = OpenOptions::new();
        o.read(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
        }
        let fd = o.open(&path)?;
        Ok(Self { path, fd })
    }
    pub fn check(&self) -> Result<()> {
        ensure!(
            self.path.canonicalize()? == self.path && same(&self.path, &self.fd.metadata()?),
            "输出目录已变化"
        );
        Ok(())
    }
    fn component(s: &str) -> Result<()> {
        ensure!(
            !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0']),
            "文件名无效"
        );
        Ok(())
    }
    pub fn child(&self, name: &str, exclusive: bool) -> Result<Self> {
        Self::component(name)?;
        self.check()?;
        let path = self.path.join(name);
        #[cfg(target_os = "macos")]
        let result = {
            let n = CString::new(name)?;
            // SAFETY: parent descriptor and component remain valid. No symlinks are followed.
            if unsafe { libc::mkdirat(self.fd.as_raw_fd(), n.as_ptr(), 0o700) } != 0 {
                let e = std::io::Error::last_os_error();
                if exclusive || e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(e.into());
                }
            }
            self.fd.sync_all()?;
            let fd = self.open(name, libc::O_RDONLY | libc::O_DIRECTORY)?;
            Self { fd, path }
        };
        #[cfg(not(target_os = "macos"))]
        let result = {
            if exclusive || !path.exists() {
                fs::create_dir(&path)?
            }
            Self::root(&path)?
        };
        result.check()?;
        Ok(result)
    }
    #[cfg(target_os = "macos")]
    fn open(&self, name: &str, flags: i32) -> Result<File> {
        let n = CString::new(name)?;
        // SAFETY: one validated component, live directory FD. On success transfer ownership once.
        let raw = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                n.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_int,
            )
        };
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { File::from_raw_fd(raw) })
    }
    pub fn file(&self, name: &str) -> Result<File> {
        Self::component(name)?;
        self.check()?;
        #[cfg(target_os = "macos")]
        {
            self.open(name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(self.path.join(name))?)
        }
    }
    pub fn sync(&self) -> Result<()> {
        self.check()?;
        self.fd.sync_all()?;
        Ok(())
    }
}

pub(super) struct Stage {
    parent: Dir,
    pub dir: Dir,
}
impl Stage {
    pub fn new(downloads: &Path, kind: &str) -> Result<Self> {
        let parent = Dir::root(downloads)?
            .child("Kuu", false)?
            .child(kind, false)?;
        let dir = parent.child(&format!(".{}.tmp", Uuid::new_v4()), true)?;
        Ok(Self { parent, dir })
    }
    fn publish(
        &self,
        source: Option<&str>,
        dest: &str,
        identity: &fs::Metadata,
    ) -> Result<PathBuf> {
        Dir::component(dest)?;
        self.parent.check()?;
        self.dir.sync()?;
        let (from, old) = match source {
            Some(s) => (&self.dir, s),
            None => (
                &self.parent,
                self.dir.path.file_name().unwrap().to_str().unwrap(),
            ),
        };
        ensure!(same(&from.path.join(old), identity), "暂存文件已变化");
        let target = self.parent.path.join(dest);
        #[cfg(target_os = "macos")]
        {
            let a = CString::new(old)?;
            let b = CString::new(dest)?;
            // SAFETY: both directory handles are live and names are single components.
            if unsafe {
                libc::renameatx_np(
                    from.fd.as_raw_fd(),
                    a.as_ptr(),
                    self.parent.fd.as_raw_fd(),
                    b.as_ptr(),
                    libc::RENAME_EXCL,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            ensure!(target.symlink_metadata().is_err(), "文件已存在");
            fs::rename(from.path.join(old), &target)?;
        }
        self.parent.sync()?;
        ensure!(same(&target, identity), "目标已变化");
        Ok(target)
    }
    pub fn finish(&self, name: &str, file: Option<&File>) -> Result<Artifact> {
        let identity = file.unwrap_or(&self.dir.fd).metadata()?;
        let path = self.publish(file.map(|_| name), name, &identity)?;
        let artifact_id = Uuid::new_v4().to_string();
        OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
            artifact_id.clone(),
            Published {
                path,
                identity,
                parent: self.parent.fd.metadata()?,
            },
        );
        Ok(Artifact {
            artifact_id,
            name: name.into(),
        })
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if self.dir.check().is_ok() {
            let _ = fs::remove_dir_all(&self.dir.path);
        }
    }
}

fn stem(title: &str) -> String {
    let mut s = String::new();
    for ch in title
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    {
        if s.len() + ch.len_utf8() > 96 {
            break;
        }
        s.push(ch)
    }
    if s.is_empty() {
        s = "Kuu-文章".into()
    }
    format!(
        "{}-{}-{}",
        s,
        chrono::Local::now().format("%Y%m%d"),
        &Uuid::new_v4().simple().to_string()[..12]
    )
}
fn literal(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\')
        }
        escaped.push(ch);
    }
    escaped
}
pub(crate) fn markdown(
    db: &Database,
    downloads: &Path,
    id: &str,
    g: i64,
    rev: i64,
) -> Result<Artifact> {
    let mut source = open_readonly_connection(&db.inner.db_path).map_err(anyhow::Error::msg)?;
    let tx = source.transaction()?;
    let (title, body, fields) = tx.query_row("SELECT title,content_markdown,author,original_url,source_type,published_at,clipped_at,tags_json,is_starred FROM articles WHERE id=? AND is_stress=0 AND trashed_at IS NULL AND trash_generation=? AND content_revision=?", params![id, g, rev], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            (
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, bool>(8)?,
            ),
        ))
    })?;
    let (author, url, kind, published, clipped, tags, starred) = fields;
    schema::verify_media(&tx, Some(id)).map_err(anyhow::Error::msg)?;
    let assets = refs(&tx, id, rev, &body)?
        .inline
        .into_iter()
        .map(|sha| Asset::read(&tx, &sha))
        .collect::<Result<Vec<_>>>()?;
    let stage = Stage::new(downloads, "Exports")?;
    let name = stem(&title);
    let md = format!("{name}.md");
    let folder = format!("{name}.assets");
    let mut out = stage.dir.file(&md)?;
    writeln!(out, "---")?;
    let source = url::Url::parse(&url)
        .ok()
        .filter(|u| {
            !crate::url_norm::is_internal_source(u) && matches!(u.scheme(), "http" | "https")
        })
        .map(|_| url);
    let time = chrono::DateTime::from_timestamp_millis(clipped)
        .ok_or_else(|| anyhow::anyhow!("剪存时间无效"))?
        .to_rfc3339();
    for (k, v) in [
        ("title", Some(title)),
        ("author", author),
        ("source", source),
        ("source_type", Some(kind)),
        ("published_at", published),
        ("clipped_at", Some(time)),
    ] {
        if let Some(s) = v {
            writeln!(out, "{k}: {}", serde_json::to_string(&s)?)?
        }
    }
    writeln!(
        out,
        "tags: {}\nstarred: {starred}\n---\n",
        serde_json::to_string(&serde_json::from_str::<Vec<String>>(&tags)?)?
    )?;
    out.write_all(body.as_bytes())?;
    {
        let mut q = tx.prepare("SELECT quote,note FROM highlights WHERE article_id=? ORDER BY paragraph_index,start_offset,end_paragraph_index,end_offset,created_at,id")?;
        for (i, row) in q
            .query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .enumerate()
        {
            let (quote, note) = row?;
            if i == 0 {
                writeln!(out, "\n\n---\n\n## 高亮与批注")?
            }
            writeln!(out, "\n### {}. 高亮\n", i + 1)?;
            for line in quote.lines() {
                writeln!(out, "> {}", literal(line))?
            }
            if !note.is_empty() {
                writeln!(out, "\n**批注**\n\n{}", literal(&note))?
            }
        }
    }
    tx.commit()?;
    let mut side = None;
    if !assets.is_empty() {
        let dir = stage.dir.child(&folder, true)?;
        writeln!(out, "\n\n## 内嵌图片\n")?;
        for (i, mut asset) in assets.into_iter().enumerate() {
            asset.copy_verified(db.media_root(), &dir)?;
            writeln!(
                out,
                "- 图片 {}：[查看原图](<{folder}/{}>)",
                i + 1,
                asset.name
            )?;
        }
        dir.sync()?;
        side = Some(dir.fd.metadata()?);
    }
    out.sync_all()?;
    if let Some(meta) = side.as_ref() {
        stage.publish(Some(&folder), &folder, meta)?;
    }
    let result = stage.finish(&md, Some(&out));
    if result.is_err()
        && stage.parent.check().is_ok()
        && !same(&stage.parent.path.join(&md), &out.metadata()?)
    {
        let path = stage.parent.path.join(folder);
        if side.is_some_and(|m| same(&path, &m)) {
            let _ = fs::remove_dir_all(path);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn raw_body_yaml_and_unlimited_appendix() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(tmp.path()).unwrap();
        let id = db.list_articles(Default::default()).await.unwrap().items[0]
            .id
            .clone();
        let c = Connection::open(&db.inner.db_path).unwrap();
        let body = "  正文\r\n![x](https://example.org/x.png)  ";
        let title = format!("../注入\n---\nkey: \"{}", "空".repeat(300));
        c.execute("UPDATE articles SET title=?,original_url='https://notes.kuu.local/12345',content_markdown=?", params![title, body]).unwrap();
        c.execute_batch("DELETE FROM highlights;
 WITH RECURSIVE n(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<5000)
 INSERT INTO highlights(id,article_id,quote,note,created_at,updated_at) SELECT 'h'||i,id,'quote','note'||i,i,i FROM articles,n").unwrap();
        let a = markdown(&db, tmp.path(), &id, 0, 1).unwrap();
        let text = fs::read_to_string(resolve(&a.artifact_id).unwrap()).unwrap();
        assert!(
            text.contains(body)
                && text.contains(&serde_json::to_string(&title).unwrap())
                && !text.contains("notes.kuu.local")
        );
        assert_eq!(text.matches("### ").count(), 5000);
        assert!(text.ends_with("note5000\n"));
        assert!(a.name.len() < 150 && !a.name.contains('/'));
        assert!(resolve("/etc/passwd").is_err());
        assert!(markdown(&db, tmp.path(), &id, 1, 1).is_err());
        c.execute_batch("UPDATE articles SET is_stress=1").unwrap();
        assert!(markdown(&db, tmp.path(), &id, 0, 1).is_err());
    }
    #[tokio::test]
    async fn inline_requires_current_mapping_and_intact_original() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(tmp.path()).unwrap();
        let id = db.list_articles(Default::default()).await.unwrap().items[0]
            .id
            .clone();
        let mut asset = generate_synthetic_stress_image(db.media_root(), 99).unwrap();
        let hash = asset.sha256.clone();
        let path = db.media_root().join(&asset.original_rel_path);
        let url = format!("https://kuu-inline.invalid/sha256/{hash}");
        asset.original_url = url.clone();
        db.attach_media_to_article(id.clone(), 1, asset)
            .await
            .unwrap();
        let c = Connection::open(&db.inner.db_path).unwrap();
        let run = || markdown(&db, tmp.path(), &id, 0, 1);
        assert!(run().is_err());
        c.execute(
            "UPDATE articles SET content_markdown=?",
            [format!("![图](<{url}>)")],
        )
        .unwrap();
        let a = run().unwrap();
        assert_eq!(
            fs::read_dir(resolve(&a.artifact_id).unwrap().with_extension("assets"))
                .unwrap()
                .count(),
            1
        );
        for i in 0..2 {
            c.execute(
                "INSERT INTO article_media_order VALUES(?,1,?,?)",
                params![id, i, url],
            )
            .unwrap();
        }
        let b = run().unwrap();
        assert_eq!(
            fs::read_to_string(resolve(&b.artifact_id).unwrap())
                .unwrap()
                .matches("查看原图")
                .count(),
            1
        );
        c.execute_batch(
            "UPDATE article_media_order SET original_url='https://cdn.example.org/a.png'",
        )
        .unwrap();
        // Both commands forward the display category through anyhow::Error::to_string.
        for error in [
            run().err().unwrap(),
            super::super::backup::backup(&db, tmp.path()).err().unwrap(),
        ] {
            assert!(
                error.to_string().starts_with("InlineReferenceUnverified"),
                "{error}"
            );
        }
        c.execute_batch("DELETE FROM article_media_order").unwrap();
        let example = format!(r#"[说明](https://example.org/ "![示例](<{url}>)")"#);
        c.execute("UPDATE articles SET content_markdown=?", [&example])
            .unwrap();
        let error = super::super::backup::backup(&db, tmp.path()).err().unwrap();
        assert!(
            error.to_string().contains("InlineReferenceUnverified"),
            "{error}"
        );
        for source in [
            example,
            format!(r#"[说明]: https://example.org/ "![示例](<{url}>)""#),
            format!("<https://example.org/![x]({url})>"),
            format!("~~~\n> ~~~\n![图](<{url}>)\n~~~"),
            format!("  \t![图](<{url}>)"),
        ] {
            c.execute("UPDATE articles SET content_markdown=?", [source])
                .unwrap();
            assert!(run()
                .err()
                .unwrap()
                .to_string()
                .starts_with("InlineReferenceUnverified"));
        }
        c.execute(
            "UPDATE articles SET content_markdown=?",
            [format!("![图](<{url}>)")],
        )
        .unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[1] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(run().is_err());
        fs::remove_file(&path).unwrap();
        assert!(run().is_err());
        assert_eq!(
            fs::read_dir(tmp.path().join("Kuu/Exports"))
                .unwrap()
                .count(),
            4
        );
    }
    #[cfg(unix)]
    #[test]
    fn reject_replaced_paths_and_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Stage::new(tmp.path(), "Exports").unwrap();
        let f = s.dir.file("test.md").unwrap();
        assert!(s.dir.file("../file").is_err());
        s.parent.file("test.md").unwrap();
        assert!(s.finish("test.md", Some(&f)).is_err());
        let f = s.dir.file("ok.md").unwrap();
        let a = s.finish("ok.md", Some(&f)).unwrap();
        let path = resolve(&a.artifact_id).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(tmp.path(), &path).unwrap();
        assert!(resolve(&a.artifact_id).is_err());
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("Kuu/Backups")).unwrap();
        assert!(Stage::new(tmp.path(), "Backups").is_err());
    }
}
