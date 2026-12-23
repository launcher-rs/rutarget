//! 历史存储：toasty（异步 ORM）+ turso（SQLite 兼容引擎）保存项目扫描快照与设置。

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::fsutil::{normalize_separators, project_key};
use crate::model::{HistoryEntry, ProjectInfo};
use crate::scan_state::TargetCache;
use crate::{Error, Result};

/// 体积缓存存储在 settings 表中的键名
const TARGET_CACHE_KEY: &str = "target_cache_v1";

/// 进程内写库串行锁：扫描收尾、清理后重算、设置保存共用同一个 Store，
/// 但它们是不同异步任务，SQLite 同一时刻只允许一个写者。先把写操作排成队，
/// 从根源上避免自己跟自己抢锁。
static DB_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 写事务遇到 busy / serialization failure 时的最长重试时间。
///
/// 进程内写已由 `DB_WRITE_LOCK` 串行化；这里的重试只兜底外部进程偶发占用。
const DB_WRITE_RETRY_FOR: Duration = Duration::from_secs(3);

/// 是否为可重试的写冲突（SQLite busy / serialization failure）。
fn is_retryable_db_error(err: &Error) -> bool {
    match err {
        Error::Db(e) => {
            // toasty 通常把 SQLite 的 busy/locked 归入 serialization failure；
            // 再按错误文本兜底，兼容驱动版本差异。
            e.is_serialization_failure() || {
                let text = e.to_string().to_lowercase();
                text.contains("database is locked") || text.contains("busy")
            }
        }
        _ => false,
    }
}

/// 写操作统一包装：先在进程内排队，再对外部偶发锁冲突做退避重试。
async fn retry_db_write<T, F, Fut>(mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let _guard = DB_WRITE_LOCK.lock().await;
    let deadline = Instant::now() + DB_WRITE_RETRY_FOR;
    let mut delay = Duration::from_millis(10);
    loop {
        match op().await {
            Err(err) if is_retryable_db_error(&err) && Instant::now() < deadline => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

/// 项目最新快照（用于 `rutarget list` 与 GUI 列表）
#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    /// 项目名
    pub name: String,
    /// 项目路径
    pub path: PathBuf,
    /// target 总大小（字节）
    pub size: u64,
    /// 快照记录时间
    pub time: SystemTime,
    /// 最后构建时间（可为空）
    pub last_build: Option<SystemTime>,
}

/// 项目表：path 唯一（upsert 冲突目标）
#[derive(Debug, toasty::Model)]
#[table = "projects"]
struct Project {
    #[key]
    #[auto]
    id: i64,
    /// 项目路径
    #[unique]
    path: String,
    /// 项目名
    name: String,
    /// 最后一次扫描时间（Unix 秒）
    last_scan: i64,
    /// 最后构建时间（Unix 秒，NULL = 从未构建）
    last_build: Option<i64>,
}

/// target 快照表：每次扫描追加一行
#[derive(Debug, toasty::Model)]
#[table = "target_stats"]
struct TargetStat {
    #[key]
    #[auto]
    id: i64,
    /// 所属项目（projects.id）
    #[index]
    project_id: i64,
    /// target 总大小（字节）
    size: i64,
    /// debug 系产物合计
    debug_size: i64,
    /// release 系产物合计
    release_size: i64,
    /// incremental 缓存合计
    incremental_size: i64,
    /// 记录时间（Unix 秒）
    time: i64,
}

/// 设置表：键值对
#[derive(Debug, toasty::Model)]
#[table = "settings"]
struct Setting {
    #[key]
    key: String,
    value: String,
}

/// 历史存储：toasty + turso，全异步。
///
/// `Store` 是廉价克隆的连接池句柄，可在异步任务间共享。
#[derive(Clone)]
pub struct Store {
    db: toasty::Db,
}

impl Store {
    /// 打开默认位置数据库（平台数据目录 / rutarget / rutarget.db）
    pub async fn open_default() -> Result<Store> {
        let base =
            dirs::data_dir().ok_or_else(|| Error::Message("无法定位用户数据目录".to_string()))?;
        let dir = base.join("rutarget");
        std::fs::create_dir_all(&dir)?;
        Self::open(&dir.join("rutarget.db")).await
    }

    /// 打开指定路径数据库（不存在则创建，建表幂等）
    pub async fn open(path: &Path) -> Result<Store> {
        let mut db = toasty::Db::builder()
            .models(toasty::models!(Project, TargetStat, Setting))
            .build(toasty_driver_turso::Turso::file(path))
            .await?;
        init_schema(&mut db).await?;
        Ok(Store { db })
    }

    /// 记录一次扫描结果（upsert 项目 + 追加快照，单事务）
    pub async fn record_scan(&self, infos: &[ProjectInfo]) -> Result<()> {
        let now = to_unix(SystemTime::now());
        retry_db_write(|| async {
            let mut db = self.db.clone();
            let mut tx = db.transaction().await?;
            for info in infos {
                // 统一分隔符后再 upsert，避免同一路径的 `/` 与 `\` 写法各占一行
                let path = normalize_separators(&info.path)
                    .to_string_lossy()
                    .into_owned();
                let last_build = info.last_build.map(to_unix);
                let project = Project::upsert_by_path(path)
                    .name(info.name.clone())
                    .last_scan(now)
                    .last_build(last_build)
                    .exec(&mut tx)
                    .await?;
                let (debug, release, incremental) = match &info.breakdown {
                    Some(b) => (b.debug_size(), b.release_size(), b.incremental_size()),
                    None => (0, 0, 0),
                };
                // 与最新快照大小一致则不新增历史行，避免无意义的重复记录
                let latest = TargetStat::filter_by_project_id(project.id)
                    .order_by(TargetStat::fields().id().desc())
                    .first()
                    .exec(&mut tx)
                    .await?;
                if let Some(prev) = latest
                    && prev.size == info.target_size as i64
                    && prev.debug_size == debug as i64
                    && prev.release_size == release as i64
                    && prev.incremental_size == incremental as i64
                {
                    continue;
                }
                toasty::create!(TargetStat {
                    project_id: project.id,
                    size: info.target_size as i64,
                    debug_size: debug as i64,
                    release_size: release as i64,
                    incremental_size: incremental as i64,
                    time: now,
                })
                .exec(&mut tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
        .await
    }

    /// 读取全部项目的最新快照（按大小降序）
    pub async fn latest_snapshots(&self) -> Result<Vec<ProjectSnapshot>> {
        let mut db = self.db.clone();
        let projects = Project::all().exec(&mut db).await?;
        // 旧版本可能把 `E:/x` 与 `E:\x` 记成两个项目，读取时按规范化 key 去重，
        // 只保留快照时间最新的一条，界面就不会显示重复项目。
        // 每个项目只查最新一行（走 project_id 索引），不再把整张表载入内存。
        let mut by_key: HashMap<String, ProjectSnapshot> = HashMap::new();
        for p in &projects {
            let Some(stat) = TargetStat::filter_by_project_id(p.id)
                .order_by(TargetStat::fields().id().desc())
                .first()
                .exec(&mut db)
                .await?
            else {
                continue;
            };
            let snap = ProjectSnapshot {
                name: p.name.clone(),
                path: PathBuf::from(&p.path),
                size: stat.size.max(0) as u64,
                time: from_unix(stat.time),
                last_build: p.last_build.map(from_unix),
            };
            let key = project_key(&snap.path);
            if by_key.get(&key).is_none_or(|cur| snap.time > cur.time) {
                by_key.insert(key, snap);
            }
        }
        let mut snaps: Vec<ProjectSnapshot> = by_key.into_values().collect();
        snaps.sort_by_key(|s| std::cmp::Reverse(s.size));
        Ok(snaps)
    }

    /// 读取项目历史（按时间倒序，limit 为条数）
    pub async fn history(&self, path: &Path, limit: usize) -> Result<Vec<HistoryEntry>> {
        let mut db = self.db.clone();
        // 同一项目的历史可能被旧版本拆到多条 project 记录里，按规范化 key 合并
        let key = project_key(path);
        let projects = Project::all().exec(&mut db).await?;
        let ids: Vec<i64> = projects
            .iter()
            .filter(|p| project_key(Path::new(&p.path)) == key)
            .map(|p| p.id)
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut stats: Vec<_> = Vec::new();
        // 只读该项目的行（走 project_id 索引），不再全表载入后过滤
        for id in ids {
            let mut rows = TargetStat::filter_by_project_id(id).exec(&mut db).await?;
            stats.append(&mut rows);
        }
        stats.sort_by_key(|s| std::cmp::Reverse((s.time, s.id)));
        stats.truncate(limit);
        Ok(stats.iter().map(to_entry).collect())
    }

    /// 清除全部大小历史快照（保留项目登记，下次扫描重新开始记录）
    pub async fn clear_history(&self) -> Result<()> {
        retry_db_write(|| async {
            let mut db = self.db.clone();
            toasty::sql::statement("DELETE FROM target_stats")
                .exec(&mut db)
                .await?;
            Ok(())
        })
        .await
    }

    /// 读取体积缓存（浅层指纹 -> 上次统计的大小/分解），损坏或缺失时返回空。
    pub async fn target_cache(&self) -> TargetCache {
        let text = self.setting(TARGET_CACHE_KEY).await.unwrap_or(None);
        let Some(text) = text else {
            return TargetCache::new();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// 写入体积缓存（按条目合并进已有缓存，调用方只需传本次变化的部分）。
    ///
    /// 合并而不是整表覆盖：扫描和清理可能同时写缓存，各自持有的是不同时刻的
    /// 快照，直接覆盖会把对方的更新丢掉。
    pub async fn save_target_cache(&self, cache: &TargetCache) -> Result<()> {
        retry_db_write(|| async {
            let mut db = self.db.clone();
            let current = Setting::all()
                .filter(Setting::fields().key().eq(TARGET_CACHE_KEY))
                .first()
                .exec(&mut db)
                .await?;
            let mut merged: TargetCache = current
                .as_ref()
                .and_then(|s| serde_json::from_str(&s.value).ok())
                .unwrap_or_default();
            merged.extend(cache.clone());
            let text = serde_json::to_string(&merged)
                .map_err(|err| Error::Message(format!("序列化体积缓存失败: {err}")))?;
            Setting::upsert_by_key(TARGET_CACHE_KEY)
                .value(&text)
                .exec(&mut db)
                .await?;
            Ok(())
        })
        .await
    }

    /// 读取设置项
    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        let mut db = self.db.clone();
        let row = Setting::all()
            .filter(Setting::fields().key().eq(key))
            .first()
            .exec(&mut db)
            .await?;
        Ok(row.map(|s| s.value))
    }

    /// 写入设置项
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        retry_db_write(|| async {
            let mut db = self.db.clone();
            Setting::upsert_by_key(key)
                .value(value)
                .exec(&mut db)
                .await?;
            Ok(())
        })
        .await
    }
}

/// 建表（幂等；DDL 与旧版 rusqlite 历史库完全一致，旧数据可直接沿用）
async fn init_schema(db: &mut toasty::Db) -> Result<()> {
    const DDL: &[&str] = &[
        "CREATE TABLE IF NOT EXISTS projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            last_scan INTEGER NOT NULL,
            last_build INTEGER
        )",
        "CREATE TABLE IF NOT EXISTS target_stats (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL,
            size INTEGER NOT NULL,
            debug_size INTEGER NOT NULL,
            release_size INTEGER NOT NULL,
            incremental_size INTEGER NOT NULL,
            time INTEGER NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )",
        // 历史查询按 project_id 过滤、按 id 取最新一条；旧库没有这个索引，补建（幂等）。
        "CREATE INDEX IF NOT EXISTS idx_target_stats_project ON target_stats(project_id, id)",
    ];
    for &ddl in DDL {
        toasty::sql::statement(ddl).exec(db).await?;
    }
    // 清理旧版无条件追加留下的连续重复快照（保留每段相同大小的首条）
    toasty::sql::statement(
        "DELETE FROM target_stats WHERE id IN (
            SELECT id FROM (
                SELECT id, size, debug_size, release_size, incremental_size,
                    LAG(size) OVER (PARTITION BY project_id ORDER BY time, id) AS ps,
                    LAG(debug_size) OVER (PARTITION BY project_id ORDER BY time, id) AS pd,
                    LAG(release_size) OVER (PARTITION BY project_id ORDER BY time, id) AS pr,
                    LAG(incremental_size) OVER (PARTITION BY project_id ORDER BY time, id) AS pi
                FROM target_stats
            ) WHERE ps IS NOT NULL
                AND size = ps AND debug_size = pd
                AND release_size = pr AND incremental_size = pi
        )",
    )
    .exec(db)
    .await?;
    Ok(())
}

/// 快照行转历史条目
fn to_entry(stat: &TargetStat) -> HistoryEntry {
    HistoryEntry {
        time: from_unix(stat.time),
        size: stat.size.max(0) as u64,
        debug_size: stat.debug_size.max(0) as u64,
        release_size: stat.release_size.max(0) as u64,
        incremental_size: stat.incremental_size.max(0) as u64,
    }
}

/// SystemTime 转 Unix 秒
fn to_unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Unix 秒转 SystemTime
fn from_unix(secs: i64) -> SystemTime {
    if secs <= 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TargetBreakdown;

    /// 临时数据库路径（测试结束自删）
    struct TempDb(PathBuf);
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn temp_db(name: &str) -> TempDb {
        let path =
            std::env::temp_dir().join(format!("rutarget-test-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        TempDb(path)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn record_and_read_history() {
        let db = temp_db("history");
        let store = Store::open(&db.0).await.unwrap();
        let mut info = ProjectInfo {
            name: "demo".to_string(),
            path: PathBuf::from("/tmp/demo"),
            target_dirs: Vec::new(),
            target_size: 1024,
            file_count: 0,
            target_breakdowns: Vec::new(),
            breakdown: Some(TargetBreakdown {
                total: 1024,
                profiles: vec![crate::ProfileBreakdown {
                    name: "debug".to_string(),
                    total: 1024,
                    incremental: 256,
                    ..Default::default()
                }],
                other: 0,
            }),
            last_build: None,
        };
        store
            .record_scan(std::slice::from_ref(&info))
            .await
            .unwrap();
        info.target_size = 2048;
        store
            .record_scan(std::slice::from_ref(&info))
            .await
            .unwrap();
        // 大小未变化：不追加历史行
        store
            .record_scan(std::slice::from_ref(&info))
            .await
            .unwrap();

        let history = store.history(Path::new("/tmp/demo"), 10).await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].size, 2048);
        assert_eq!(history[1].size, 1024);
        assert_eq!(history[1].incremental_size, 256);

        let snaps = store.latest_snapshots().await.unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].name, "demo");
        assert_eq!(snaps[0].size, 2048);

        store.clear_history().await.unwrap();
        assert!(
            store
                .history(Path::new("/tmp/demo"), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// 旧版本可能把同一路径的 `/` 与 `\` 写法各存一条项目记录
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_duplicate_paths_are_deduped() {
        let db = temp_db("legacy-duplicate");
        let store = Store::open(&db.0).await.unwrap();
        let mut conn = store.db.clone();
        let old = toasty::create!(Project {
            path: "E:/code/demo".to_string(),
            name: "demo".to_string(),
            last_scan: 100,
            last_build: None,
        })
        .exec(&mut conn)
        .await
        .unwrap();
        let new = toasty::create!(Project {
            path: "E:\\code\\demo".to_string(),
            name: "demo".to_string(),
            last_scan: 200,
            last_build: None,
        })
        .exec(&mut conn)
        .await
        .unwrap();
        toasty::create!(TargetStat {
            project_id: old.id,
            size: 1000,
            debug_size: 1000,
            release_size: 0,
            incremental_size: 0,
            time: 100,
        })
        .exec(&mut conn)
        .await
        .unwrap();
        toasty::create!(TargetStat {
            project_id: new.id,
            size: 2000,
            debug_size: 2000,
            release_size: 0,
            incremental_size: 0,
            time: 200,
        })
        .exec(&mut conn)
        .await
        .unwrap();

        let snaps = store.latest_snapshots().await.unwrap();
        assert_eq!(snaps.len(), 1, "同一项目的两种路径写法应合并为一条");
        assert_eq!(snaps[0].size, 2000, "应保留时间最新的快照");

        let history = store.history(Path::new("E:/code/demo"), 10).await.unwrap();
        assert_eq!(history.len(), 2, "历史应合并两条项目记录的数据");
        assert_eq!(history[0].size, 2000);
        assert_eq!(history[1].size, 1000);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn target_cache_writes_merge_instead_of_overwriting() {
        use crate::scan_state::TargetCacheEntry;

        let db = temp_db("cache-merge");
        let store = Store::open(&db.0).await.unwrap();

        let mut first = TargetCache::new();
        first.insert(
            "a".to_string(),
            TargetCacheEntry {
                fingerprint: 1,
                size: 10,
                ..Default::default()
            },
        );
        store.save_target_cache(&first).await.unwrap();

        // 另一个写入者只带自己的条目：不能把 a 覆盖掉
        let mut second = TargetCache::new();
        second.insert(
            "b".to_string(),
            TargetCacheEntry {
                fingerprint: 2,
                size: 20,
                ..Default::default()
            },
        );
        store.save_target_cache(&second).await.unwrap();

        let loaded = store.target_cache().await;
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["a"].size, 10);
        assert_eq!(loaded["b"].size, 20);

        // 同一个 key 以新值为准
        let mut third = TargetCache::new();
        third.insert(
            "a".to_string(),
            TargetCacheEntry {
                fingerprint: 3,
                size: 30,
                ..Default::default()
            },
        );
        store.save_target_cache(&third).await.unwrap();
        assert_eq!(store.target_cache().await["a"].size, 30);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setting_roundtrip() {
        let db = temp_db("settings");
        let store = Store::open(&db.0).await.unwrap();
        assert_eq!(store.setting("scan_root").await.unwrap(), None);
        store
            .set_setting("scan_root", "D:\\Projects")
            .await
            .unwrap();
        store.set_setting("scan_root", "/code").await.unwrap();
        assert_eq!(
            store.setting("scan_root").await.unwrap().as_deref(),
            Some("/code")
        );
    }
}
