//! 条目树的磁盘缓存：重新打开工程时不再解析每个源文件。
//!
//! 缓存键 = 文件内容（[`SourceFile::declared`]）+ 文件名 + 对它生效的 `lombok.config`，
//! 这些是 lowering 的全部输入，任何一项变化都查不到旧条目，文件按今天的办法重新解析。
//! 每个工作区源码根一个缓存文件，放在 `java-analyzer/declarations/`（类路径索引的
//! `index/` 旁边）。条目树按 `postcard` 编码，文件头记录写出它的可执行文件的大小和
//! 时间戳：别的构建直接忽略并改写，不用靠手动升版本。校验和对不上、读不出来都静默
//! 回退到解析。`SourceMap` 不落盘，谁需要位置谁从源码现建。

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::SystemTime,
};

use rustc_hash::FxHashMap;

use crate::{data::ItemTree, index::lombok_config, lombok::LombokConfig};

static ENABLED: AtomicBool = AtomicBool::new(false);

static CACHE_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

type FolderTrees = FxHashMap<u64, Arc<ItemTree>>;

/// 已加载的各源码根的条目；`None` 表示这个根的缓存文件不存在或读不出来，不再重读。
static LOADED: OnceLock<Mutex<FxHashMap<PathBuf, Option<Arc<FolderTrees>>>>> = OnceLock::new();

/// 只有语言服务器打开这个缓存（`persistDeclarations` 设置）；库用户永远不写这些文件。
pub fn set_declarations_cache_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 测试用：把缓存目录挪到别处，已加载的条目一并作废。
#[doc(hidden)]
pub fn set_declarations_cache_dir(dir: Option<PathBuf>) {
    *CACHE_DIR.get_or_init(|| Mutex::new(None)).lock().unwrap() = dir;
    LOADED
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .unwrap()
        .clear();
}

fn cache_dir() -> Option<PathBuf> {
    if let Some(dir) = &*CACHE_DIR.get_or_init(|| Mutex::new(None)).lock().unwrap() {
        return Some(dir.clone());
    }
    Some(
        dirs::cache_dir()?
            .join("java-analyzer")
            .join("declarations"),
    )
}

/// `file` 所在源码根的路径；散落文件和库源码没有。
fn folder_of(db: &dyn base_db::Db, file: base_db::SourceFile) -> Option<PathBuf> {
    match base_db::file_entry(db, file.file_id(db))?.kind {
        base_db::FileKind::Workspace { .. } => {}
        base_db::FileKind::Library { .. } => return None,
    }
    let dir = file.dir(db);
    let project = base_db::workspace(db).project(db);
    let (_, root) = project.source_root_of(Path::new(&format!("{dir}/")))?;
    Some(root.path.clone())
}

/// 条目树的缓存键。和 `ItemTree::eq` 一样不含位置：`SourceMap` 由源码现建。
fn tree_key(db: &dyn base_db::Db, file: base_db::SourceFile) -> u64 {
    let config = lombok_config(db, file.dir(db).clone());
    key(file.declared(db).as_ref(), file.name(db).as_str(), config)
}

fn key(text: &str, name: &str, config: &LombokConfig) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    name.hash(&mut hasher);
    config.hash(&mut hasher);
    hasher.finish()
}

/// 缓存里每个源码根的条目：文件缓存键 → 条目树。
pub(crate) fn restored_tree(
    db: &dyn base_db::Db,
    file: base_db::SourceFile,
) -> Option<Arc<ItemTree>> {
    if !enabled() {
        return None;
    }
    let folder = folder_of(db, file)?;
    let key = tree_key(db, file);
    folder_trees(&folder).get(&key).cloned()
}

fn folder_trees(folder: &Path) -> Arc<FolderTrees> {
    let mut loaded = LOADED
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .unwrap();
    loaded
        .entry(folder.to_path_buf())
        .or_insert_with(|| {
            read_file(&cache_file(folder)?)
                .map(|trees| Arc::new(trees.into_iter().collect::<FolderTrees>()))
        })
        .clone()
        .unwrap_or_default()
}

/// 写出各个源码根的缓存文件：只保留这次会话里见过的文件的条目，内容没变的根不重写。
/// 上次会话之后改过的文件这次会解析（键对不上），写回后旧条目随之清掉。
pub fn save_declarations_cache(db: &dyn base_db::Db) {
    if !enabled() {
        return;
    }
    let Some(build) = BuildStamp::current() else {
        return;
    };
    let mut folders: FxHashMap<PathBuf, Vec<(u64, Arc<ItemTree>)>> = FxHashMap::default();
    for (_, file) in base_db::workspace(db).files(db).workspace_files() {
        let Some(folder) = folder_of(db, file) else {
            continue;
        };
        let tree = crate::index::item_tree(db, file);
        folders
            .entry(folder)
            .or_default()
            .push((tree_key(db, file), tree));
    }
    let mut folders: Vec<_> = folders.into_iter().collect();
    folders.sort_by(|a, b| a.0.cmp(&b.0));
    for (folder, mut trees) in folders {
        trees.sort_by_key(|(key, _)| *key);
        let expected: FolderTrees = trees
            .iter()
            .map(|(key, tree)| (*key, tree.clone()))
            .collect();
        if *folder_trees(&folder) == expected {
            continue;
        }
        let Some(path) = cache_file(&folder) else {
            continue;
        };
        let file = CachedFile {
            build: build.clone(),
            trees: trees
                .into_iter()
                .map(|(key, tree)| CachedTree {
                    key,
                    tree: (*tree).clone(),
                })
                .collect(),
        };
        match encode_file(&file) {
            Ok(bytes) => {
                if let Err(err) = replace_file(&path, &bytes) {
                    tracing::debug!("写声明缓存 {} 失败: {err}", path.display());
                }
            }
            Err(err) => tracing::debug!("编码声明缓存失败: {err}"),
        }
        let trees: FolderTrees = file
            .trees
            .into_iter()
            .map(|entry| (entry.key, Arc::new(entry.tree)))
            .collect();
        LOADED
            .get_or_init(|| Mutex::new(FxHashMap::default()))
            .lock()
            .unwrap()
            .insert(folder, Some(Arc::new(trees)));
    }
}

fn cache_file(folder: &Path) -> Option<PathBuf> {
    let mut hasher = DefaultHasher::new();
    folder.hash(&mut hasher);
    Some(cache_dir()?.join(format!("{:016x}.decl", hasher.finish())))
}

/// 写出它的可执行文件的标记；对不上就说明换了构建，缓存整个作废。
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BuildStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, i64, i64),
}

impl BuildStamp {
    fn current() -> Option<BuildStamp> {
        let meta = fs::metadata(std::env::current_exe().ok()?).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(BuildStamp {
                len: meta.len(),
                modified: meta.modified().ok()?,
                identity: (meta.ino(), meta.ctime(), meta.ctime_nsec()),
            })
        }
        #[cfg(not(unix))]
        Some(BuildStamp {
            len: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedTree {
    key: u64,
    tree: ItemTree,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedFile {
    build: BuildStamp,
    trees: Vec<CachedTree>,
}

fn encode_file(file: &CachedFile) -> std::io::Result<Vec<u8>> {
    let bytes =
        postcard::to_allocvec(file).map_err(|err| std::io::Error::other(err.to_string()))?;
    let mut out = Vec::with_capacity(bytes.len() + 8);
    let mut checksum = DefaultHasher::new();
    bytes.hash(&mut checksum);
    out.extend_from_slice(&checksum.finish().to_le_bytes());
    out.extend_from_slice(&bytes);
    Ok(out)
}

/// 校验和、构建标记、解码三者都对得上才返回条目，其余情况当作没有缓存。
fn read_file(path: &Path) -> Option<Vec<(u64, Arc<ItemTree>)>> {
    let bytes = fs::read(path).ok()?;
    let (sum, bytes) = bytes.split_first_chunk::<8>()?;
    let mut checksum = DefaultHasher::new();
    bytes.hash(&mut checksum);
    if checksum.finish().to_le_bytes() != *sum {
        return None;
    }
    let file: CachedFile = postcard::from_bytes(bytes).ok()?;
    if file.build != BuildStamp::current()? {
        return None;
    }
    Some(
        file.trees
            .into_iter()
            .map(|entry| (entry.key, Arc::new(entry.tree)))
            .collect(),
    )
}

/// 先写临时文件再改名，避免并发启动的两个进程读到写了一半的缓存。
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(all(test, feature = "disk-cache"))]
mod tests {
    use super::*;

    fn file_in(test: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ja-decl-{test}-{}", std::process::id()));
        (dir.clone(), dir.join("case.decl"))
    }

    fn sample(text: &str) -> ItemTree {
        let cu = syntax::ast::CompilationUnit::parse(text).tree();
        crate::lower::lower_file(&cu).0
    }

    fn sample_file() -> CachedFile {
        CachedFile {
            build: BuildStamp::current().unwrap(),
            trees: vec![CachedTree {
                key: 42,
                tree: sample("class A { int f; }"),
            }],
        }
    }

    #[test]
    fn round_trip_restores_equal_trees() {
        let (dir, path) = file_in("round-trip");
        let file = sample_file();
        replace_file(&path, &encode_file(&file).unwrap()).unwrap();
        let restored = read_file(&path).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].0, 42);
        assert_eq!(&*restored[0].1, &file.trees[0].tree);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupted_file_is_ignored() {
        let (dir, path) = file_in("corrupted");
        let mut bytes = encode_file(&sample_file()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] = bytes[last].wrapping_add(1);
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert_eq!(read_file(&path), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_of_another_build_is_ignored() {
        let (dir, path) = file_in("another-build");
        let mut file = sample_file();
        file.build = BuildStamp {
            len: file.build.len + 1,
            modified: file.build.modified,
            #[cfg(unix)]
            identity: file.build.identity,
        };
        replace_file(&path, &encode_file(&file).unwrap()).unwrap();
        assert_eq!(read_file(&path), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn key_covers_every_input_of_lowering() {
        let config = LombokConfig::default();
        let base = key("class A {}", "A", &config);
        assert_eq!(base, key("class A {}", "A", &config));
        assert_ne!(base, key("class A { int f; }", "A", &config));
        assert_ne!(base, key("class A {}", "B", &config));
        let mut fluent = config.clone();
        fluent.fluent = Some(true);
        assert_ne!(base, key("class A {}", "A", &fluent));
    }
}
