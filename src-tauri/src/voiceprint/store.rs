// 声纹库的 SQLite 读写。表结构见 db/mod.rs v25。

use std::collections::BTreeMap;

use sqlx::SqlitePool;
use tauri::{AppHandle, Manager, Runtime};

use super::VoiceprintError;
use super::matcher::{Library, Person};
use super::model::MODEL;
use crate::db;

/// 每人参与匹配的样本上限（取最近的）。样本越多，「最像的几份」越容易碰巧像上别人。
const MAX_SAMPLES_PER_PERSON: usize = 20;

pub struct PersonRow {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
}

pub struct SampleRow {
    pub meeting_id: String,
    pub speaker_id: i32,
    pub person_id: String,
    pub embedding: Vec<f32>,
    pub seconds: f32,
    pub created_at: i64,
}

pub struct MeetingRow {
    pub id: String,
    pub created_at: i64,
    pub audio_path: Option<String>,
    pub transcript_path: Option<String>,
    /// 全部已有名字的说话人。
    pub names: BTreeMap<i32, String>,
    /// 其中自动认出来的编号。
    pub auto: Vec<i32>,
}

impl MeetingRow {
    /// 用户亲手确认过的名字——只有这些能用来学声纹，否则一次误认会自我强化。
    pub fn confirmed(&self) -> BTreeMap<i32, String> {
        self.names
            .iter()
            .filter(|(id, _)| !self.auto.contains(id))
            .map(|(id, name)| (*id, name.clone()))
            .collect()
    }
}

fn db_error(e: impl std::fmt::Display) -> VoiceprintError {
    VoiceprintError::new("voiceprint_db_error", e)
}

/// 复用 tauri-plugin-sql 的连接池，理由见 `meetings::persist_meeting_history`。
pub async fn pool<R: Runtime>(app: &AppHandle<R>) -> Result<SqlitePool, VoiceprintError> {
    let instances = app.state::<tauri_plugin_sql::DbInstances>();
    let map = instances.0.read().await;
    #[allow(irrefutable_let_patterns)]
    let Some(tauri_plugin_sql::DbPool::Sqlite(pool)) = map.get(db::DB_URL) else {
        return Err(db_error("database not loaded"));
    };
    Ok(pool.clone())
}

fn encode(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn decode(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

pub async fn people(pool: &SqlitePool) -> Result<Vec<PersonRow>, VoiceprintError> {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id, name, aliases FROM voice_people ORDER BY created_at, id")
            .fetch_all(pool)
            .await
            .map_err(db_error)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, aliases)| PersonRow {
            id,
            name,
            aliases: serde_json::from_str(&aliases).unwrap_or_default(),
        })
        .collect())
}

/// 当前模型的全部样本，新的在前。
pub async fn samples(pool: &SqlitePool) -> Result<Vec<SampleRow>, VoiceprintError> {
    let rows: Vec<(String, i32, String, Vec<u8>, f64, i64)> = sqlx::query_as(
        "SELECT meeting_id, speaker_id, person_id, embedding, seconds, created_at
         FROM voice_samples WHERE model = ?1 ORDER BY created_at DESC, speaker_id",
    )
    .bind(MODEL.id)
    .fetch_all(pool)
    .await
    .map_err(db_error)?;
    Ok(rows
        .into_iter()
        .map(|r| SampleRow {
            meeting_id: r.0,
            speaker_id: r.1,
            person_id: r.2,
            embedding: decode(&r.3),
            seconds: r.4 as f32,
            created_at: r.5,
        })
        .collect())
}

/// 匹配用的声纹库。`except_meeting`：给一场旧会议认人时不能拿它自己的样本比。
pub async fn library(
    pool: &SqlitePool,
    except_meeting: Option<&str>,
) -> Result<Library, VoiceprintError> {
    let mut by_person: BTreeMap<String, Vec<Vec<f32>>> = BTreeMap::new();
    for sample in samples(pool).await? {
        if Some(sample.meeting_id.as_str()) == except_meeting {
            continue;
        }
        let list = by_person.entry(sample.person_id).or_default();
        if list.len() < MAX_SAMPLES_PER_PERSON {
            list.push(sample.embedding);
        }
    }
    Ok(Library {
        people: people(pool)
            .await?
            .into_iter()
            .filter_map(|p| {
                Some(Person {
                    samples: by_person.remove(&p.id)?,
                    id: p.id,
                    name: p.name,
                })
            })
            .collect(),
    })
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

async fn find_person(pool: &SqlitePool, name: &str) -> Result<Option<PersonRow>, VoiceprintError> {
    let mut all = people(pool).await?;
    let index = all
        .iter()
        .position(|p| same_name(&p.name, name))
        .or_else(|| {
            all.iter()
                .position(|p| p.aliases.iter().any(|a| same_name(a, name)))
        });
    Ok(index.map(|i| all.swap_remove(i)))
}

/// 按名字（或别名）找人，没有就新建。
pub async fn person_for_name(pool: &SqlitePool, name: &str) -> Result<String, VoiceprintError> {
    if let Some(p) = find_person(pool, name).await? {
        return Ok(p.id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO voice_people (id, name, created_at) VALUES (?1, ?2, ?3)")
        .bind(&id)
        .bind(name.trim())
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(pool)
        .await
        .map_err(db_error)?;
    Ok(id)
}

pub async fn put_sample(pool: &SqlitePool, sample: &SampleRow) -> Result<(), VoiceprintError> {
    sqlx::query(
        "INSERT OR REPLACE INTO voice_samples
         (meeting_id, speaker_id, person_id, model, embedding, seconds, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(&sample.meeting_id)
    .bind(sample.speaker_id)
    .bind(&sample.person_id)
    .bind(MODEL.id)
    .bind(encode(&sample.embedding))
    .bind(f64::from(sample.seconds))
    .bind(sample.created_at)
    .execute(pool)
    .await
    .map_err(db_error)?;
    Ok(())
}

pub async fn reassign_sample(
    pool: &SqlitePool,
    meeting_id: &str,
    speaker_id: i32,
    person_id: &str,
) -> Result<(), VoiceprintError> {
    sqlx::query(
        "UPDATE voice_samples SET person_id = ?3 WHERE meeting_id = ?1 AND speaker_id = ?2",
    )
    .bind(meeting_id)
    .bind(speaker_id)
    .bind(person_id)
    .execute(pool)
    .await
    .map_err(db_error)?;
    Ok(())
}

pub async fn delete_sample(
    pool: &SqlitePool,
    meeting_id: &str,
    speaker_id: i32,
) -> Result<(), VoiceprintError> {
    sqlx::query("DELETE FROM voice_samples WHERE meeting_id = ?1 AND speaker_id = ?2")
        .bind(meeting_id)
        .bind(speaker_id)
        .execute(pool)
        .await
        .map_err(db_error)?;
    Ok(())
}

/// 清掉没有任何样本的人（改错字、换人之后留下的空壳）。
pub async fn prune_people(pool: &SqlitePool) -> Result<(), VoiceprintError> {
    sqlx::query("DELETE FROM voice_people WHERE id NOT IN (SELECT person_id FROM voice_samples)")
        .execute(pool)
        .await
        .map_err(db_error)?;
    Ok(())
}

async fn write_person(pool: &SqlitePool, person: &PersonRow) -> Result<(), VoiceprintError> {
    let aliases = serde_json::to_string(&person.aliases).map_err(db_error)?;
    sqlx::query("UPDATE voice_people SET name = ?2, aliases = ?3 WHERE id = ?1")
        .bind(&person.id)
        .bind(&person.name)
        .bind(aliases)
        .execute(pool)
        .await
        .map_err(db_error)?;
    Ok(())
}

async fn person(pool: &SqlitePool, id: &str) -> Result<PersonRow, VoiceprintError> {
    people(pool)
        .await?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| db_error(format!("person not found: {id}")))
}

fn add_alias(aliases: &mut Vec<String>, primary: &str, alias: String) {
    if !same_name(primary, &alias) && !aliases.iter().any(|a| same_name(a, &alias)) {
        aliases.push(alias);
    }
}

/// 改名；旧名字留作别名。新名字已属于另一个人时，两人合并成一个。
pub async fn rename_person(pool: &SqlitePool, id: &str, name: &str) -> Result<(), VoiceprintError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(db_error("empty name"));
    }
    if let Some(other) = find_person(pool, name).await?
        && other.id != id
    {
        merge_people(pool, id, &other.id).await?;
        // 命中的可能是对方的别名：用户刚输入的写法才是想看到的名字。
        return Box::pin(rename_person(pool, &other.id, name)).await;
    }
    let mut person = person(pool, id).await?;
    let old = std::mem::replace(&mut person.name, name.to_string());
    person.aliases.retain(|a| !same_name(a, name));
    add_alias(&mut person.aliases, name, old);
    write_person(pool, &person).await
}

/// 把 `from` 并入 `into`：样本归 `into`，名字与别名都留作 `into` 的别名。
pub async fn merge_people(
    pool: &SqlitePool,
    from: &str,
    into: &str,
) -> Result<(), VoiceprintError> {
    if from == into {
        return Ok(());
    }
    let source = person(pool, from).await?;
    let mut target = person(pool, into).await?;
    let primary = target.name.clone();
    for alias in std::iter::once(source.name).chain(source.aliases) {
        add_alias(&mut target.aliases, &primary, alias);
    }
    let mut tx = pool.begin().await.map_err(db_error)?;
    sqlx::query("UPDATE voice_samples SET person_id = ?2 WHERE person_id = ?1")
        .bind(from)
        .bind(into)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    sqlx::query("DELETE FROM voice_people WHERE id = ?1")
        .bind(from)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    sqlx::query("UPDATE voice_people SET aliases = ?2 WHERE id = ?1")
        .bind(into)
        .bind(serde_json::to_string(&target.aliases).map_err(db_error)?)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)
}

/// 删除一个人和他的全部声纹；`None` = 清空整个声纹库（含旧模型的样本）。
pub async fn delete_people(pool: &SqlitePool, id: Option<&str>) -> Result<(), VoiceprintError> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    for (table, column) in [("voice_samples", "person_id"), ("voice_people", "id")] {
        let sql = format!("DELETE FROM {table} WHERE ?1 IS NULL OR {column} = ?1");
        sqlx::query(&sql)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
    }
    tx.commit().await.map_err(db_error)
}

/// 会议的说话人信息；`meeting_id` 为 None 时返回所有标过名字的会议，旧的在前。
pub async fn meetings(
    pool: &SqlitePool,
    meeting_id: Option<&str>,
) -> Result<Vec<MeetingRow>, VoiceprintError> {
    type Row = (
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, created_at, audio_path, transcript_path, speaker_names_json, speaker_auto_json
         FROM history
         WHERE type = 'meeting' AND (id = ?1 OR (?1 IS NULL AND speaker_names_json IS NOT NULL))
         ORDER BY created_at",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(db_error)?;
    Ok(rows
        .into_iter()
        .map(|r| MeetingRow {
            id: r.0,
            created_at: r.1,
            audio_path: r.2,
            transcript_path: r.3,
            names: parse_names(r.4.as_deref()),
            auto: r
                .5
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
        })
        .collect())
}

fn parse_names(json: Option<&str>) -> BTreeMap<i32, String> {
    let raw: BTreeMap<String, String> = json
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    raw.into_iter()
        .filter_map(|(id, name)| {
            let name = name.trim();
            (!name.is_empty()).then_some((id.parse().ok()?, name.to_string()))
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// 只含声纹相关表的内存库；建表语句直接取自真实迁移。
    pub(crate) async fn memory_pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for migration in db::migrations() {
            sqlx::raw_sql(migration.sql).execute(&pool).await.unwrap();
        }
        pool
    }

    async fn sample(pool: &SqlitePool, meeting: &str, speaker: i32, person: &str, v: Vec<f32>) {
        put_sample(
            pool,
            &SampleRow {
                meeting_id: meeting.into(),
                speaker_id: speaker,
                person_id: person.into(),
                embedding: v,
                seconds: 20.0,
                created_at: 1,
            },
        )
        .await
        .unwrap();
    }

    // 合并之后再写到旧名字，要归到合并后的人，而不是又冒出一个新的人。
    #[tokio::test]
    async fn merged_names_keep_resolving_to_one_person() {
        let pool = memory_pool().await;
        let a = person_for_name(&pool, "张总").await.unwrap();
        let b = person_for_name(&pool, "ZhangMin").await.unwrap();
        sample(&pool, "m1", 0, &a, vec![1.0, 0.0]).await;
        sample(&pool, "m2", 0, &b, vec![0.9, 0.1]).await;

        merge_people(&pool, &b, &a).await.unwrap();
        assert_eq!(person_for_name(&pool, " zhangmin ").await.unwrap(), a);
        let lib = library(&pool, None).await.unwrap();
        assert_eq!(lib.people.len(), 1);
        assert_eq!(lib.people[0].samples.len(), 2);
        assert_eq!(lib.people[0].name, "张总");

        // 给旧会议认人时不拿它自己的样本。
        let lib = library(&pool, Some("m1")).await.unwrap();
        assert_eq!(lib.people[0].samples, vec![vec![0.9, 0.1]]);
    }

    #[tokio::test]
    async fn renaming_to_an_existing_name_merges_the_two() {
        let pool = memory_pool().await;
        let a = person_for_name(&pool, "张敏").await.unwrap();
        let b = person_for_name(&pool, "张总").await.unwrap();
        rename_person(&pool, &a, "张岷").await.unwrap();
        rename_person(&pool, &b, "张敏").await.unwrap();

        let all = people(&pool).await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "张敏");
        let mut aliases = all[0].aliases.clone();
        aliases.sort();
        assert_eq!(aliases, vec!["张岷", "张总"]);
    }

    #[tokio::test]
    async fn deletes_one_person_or_everything() {
        let pool = memory_pool().await;
        let a = person_for_name(&pool, "A").await.unwrap();
        let b = person_for_name(&pool, "B").await.unwrap();
        sample(&pool, "m1", 0, &a, vec![1.0]).await;
        sample(&pool, "m1", 1, &b, vec![1.0]).await;

        delete_people(&pool, Some(&a)).await.unwrap();
        assert_eq!(people(&pool).await.unwrap()[0].id, b);
        assert_eq!(samples(&pool).await.unwrap().len(), 1);

        delete_people(&pool, None).await.unwrap();
        assert!(people(&pool).await.unwrap().is_empty());
        assert!(samples(&pool).await.unwrap().is_empty());
    }

    // 自动认出来的名字不能反过来当学习样本，否则认错一次就会越错越深。
    #[test]
    fn only_user_confirmed_names_are_learned() {
        let row = MeetingRow {
            id: "m".into(),
            created_at: 0,
            audio_path: None,
            transcript_path: None,
            names: parse_names(Some(r#"{"0":"张总","1":"李雷","2":" ","x":"y"}"#)),
            auto: vec![1],
        };
        assert_eq!(row.confirmed(), BTreeMap::from([(0, "张总".to_string())]));
    }
}
