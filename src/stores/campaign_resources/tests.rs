use super::*;
use serde::{Deserialize, Serialize};
use std::sync::{
    LazyLock,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Notify;
static ENTERED: LazyLock<Notify> = LazyLock::new(Notify::new);
static CONTINUE: LazyLock<Notify> = LazyLock::new(Notify::new);
static PAUSE: AtomicBool = AtomicBool::new(false);
#[derive(Clone, Default, Serialize, Deserialize)]
struct Count {
    samples: i64,
}
impl Combine for Count {
    fn combine(&mut self, b: &Self) {
        self.samples += b.samples;
    }
}
impl Resource for Count {
    const KIND: &'static str = "publication-race-test";
    async fn leaf(
        conn: &mut PgConnection,
        _: &Settings,
        child: i32,
    ) -> Result<Option<Self>, sqlx::Error> {
        let samples = sqlx::query_scalar(
            "SELECT nr_completed_samples FROM run_tasks WHERE run_id=$1 AND name='infer'",
        )
        .bind(child)
        .fetch_one(conn)
        .await?;
        if PAUSE.swap(false, Ordering::SeqCst) {
            ENTERED.notify_one();
            CONTINUE.notified().await;
        }
        Ok(Some(Self { samples }))
    }
}
#[tokio::test]
#[ignore = "requires an isolated migrated postgres database"]
async fn publications_during_cold_reduction_survive_acknowledgement() {
    let pool = PgPool::connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let parent:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,integration_params) VALUES('cache-race','{}','{}') RETURNING id").fetch_one(&pool).await.unwrap();
    let task:i64=sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml) VALUES($1,'campaign',0,'{\"kind\":\"integration_campaign\",\"children\":[{\"name\":\"A\",\"coefficient\":1}]}','') RETURNING id").bind(parent).fetch_one(&pool).await.unwrap();
    let child:i32=sqlx::query_scalar("INSERT INTO runs(name,point_spec,integration_params,parent_run_id,parent_task_id,spawn_kind,spawn_label) VALUES('A','{}','{}',$1,$2,'integration_campaign','A') RETURNING id").bind(parent).bind(task).fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml) VALUES($1,'infer',0,'{\"kind\":\"sample\"}','')").bind(child).execute(&pool).await.unwrap();
    sqlx::query("SELECT campaign_resource_changed($1,$2,$3,'test')")
        .bind(task)
        .bind(child)
        .bind(Count::KIND)
        .execute(&pool)
        .await
        .unwrap();
    let settings = settings(&pool, parent, task).await.unwrap().unwrap();
    PAUSE.store(true, Ordering::SeqCst);
    let reader_pool = pool.clone();
    let reader_settings = settings.clone();
    let reader =
        tokio::spawn(async move { load::<Count>(&reader_pool, &reader_settings).await.unwrap() });
    ENTERED.notified().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "UPDATE run_tasks SET nr_produced_samples=32,nr_completed_samples=32 WHERE run_id=$1",
        )
        .bind(child)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("SELECT campaign_resource_changed($1,$2,$3,'test')")
            .bind(task)
            .bind(child)
            .bind(Count::KIND)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    })
    .await
    .expect("a cache build must not block publication");
    CONTINUE.notify_one();
    assert_eq!(
        reader.await.unwrap().value.samples,
        0,
        "the first reduction has one consistent snapshot"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM campaign_resource_dirty WHERE task_id=$1 AND kind=$2",
    )
    .bind(task)
    .bind(Count::KIND)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        pending, 1,
        "newer publication survives acknowledgement of the old one"
    );
    let next = load::<Count>(&pool, &settings).await.unwrap();
    assert_eq!(next.value.samples, 32);
    assert_eq!(next.refreshed, 1);
    let same = load::<Count>(&pool, &settings).await.unwrap();
    assert_eq!(same.value.samples, 32);
    assert_eq!(same.refreshed, 0);
    assert_eq!(same.revision, next.revision);
    sqlx::query("DELETE FROM runs WHERE id=$1")
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}
