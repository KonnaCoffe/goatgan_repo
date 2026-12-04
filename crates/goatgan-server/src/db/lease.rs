//! One server per database. The server keeps repositories, jobs and access
//! times in memory, so two servers on one database would undo each other's
//! work. A database server can be reached from many hosts, so the server
//! holds the single row of `server_lease` and renews it; a second server
//! (or a command run on another host) finds it held and stops. A SQLite file
//! is guarded by `goatgan.lock` in its folder instead.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::backend::Pool;
use super::sql::q;
use super::{now_unix, Db};

/// A lease not renewed for this long is free.
const TTL: i64 = 30;
const RENEW: Duration = Duration::from_secs(10);

pub(super) struct Lease {
    holder: String,
    stop: CancellationToken,
}

fn holder() -> String {
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown-host".into());
    let mut nonce = [0u8; 4];
    let _ = getrandom::fill(&mut nonce);
    format!("{host} pid {} {}", std::process::id(), hex::encode(nonce))
}

impl Db {
    /// Takes the lease, or fails while another holder's is live; then
    /// renews it every 10 seconds until [`Db::close`].
    pub async fn take_lease(&mut self) -> anyhow::Result<()> {
        let holder = holder();
        let d = self.dialect();
        let mut tx = self.pool.begin(true).await?;
        let row: Option<(String, i64)> = q(format!(
            "SELECT holder, expires_at FROM {} WHERE id=1{}",
            d.locked("server_lease"),
            d.for_update()
        ))
        .fetch_optional(&mut tx)
        .await?;
        let now = now_unix();
        match row {
            Some((other, until)) if until > now => anyhow::bail!(
                "another server ({other}) uses this database; it holds the lease for {}s more",
                until - now
            ),
            Some(_) => {
                q("UPDATE server_lease SET holder=?, expires_at=? WHERE id=1")
                    .bind(&holder)
                    .bind(now + TTL)
                    .execute(&mut tx)
                    .await?;
            }
            None => {
                let taken = q("INSERT INTO server_lease(id, holder, expires_at) VALUES (1,?,?)")
                    .bind(&holder)
                    .bind(now + TTL)
                    .execute(&mut tx)
                    .await;
                if let Err(e) = taken {
                    anyhow::ensure!(
                        !super::sql::is_unique_violation(&e),
                        "another server took the database lease just now"
                    );
                    return Err(e);
                }
            }
        }
        tx.commit().await?;
        let lease = Arc::new(Lease {
            holder,
            stop: CancellationToken::new(),
        });
        tokio::spawn(renew(self.pool.clone(), lease.clone()));
        self.lease = Some(lease);
        Ok(())
    }
}

async fn renew(pool: Pool, lease: Arc<Lease>) {
    let mut tick = tokio::time::interval(RENEW);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = lease.stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        let res = q("UPDATE server_lease SET expires_at=? WHERE id=1 AND holder=?")
            .bind(now_unix() + TTL)
            .bind(&lease.holder)
            .execute(&pool)
            .await;
        match res {
            Ok(d) if d.rows_affected() == 1 => {}
            Ok(_) => tracing::error!("the database lease went to another server"),
            Err(e) => tracing::warn!(err = %format!("{e:#}"), "renewing the database lease"),
        }
    }
}

impl Lease {
    pub(super) async fn release(&self, pool: &Pool) {
        self.stop.cancel();
        let res = q("DELETE FROM server_lease WHERE id=1 AND holder=?")
            .bind(&self.holder)
            .execute(pool)
            .await;
        if let Err(e) = res {
            tracing::warn!(err = %format!("{e:#}"), "releasing the database lease");
        }
    }
}
