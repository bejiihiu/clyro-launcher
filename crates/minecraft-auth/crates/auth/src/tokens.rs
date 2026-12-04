//! One async mutex per account, so two refreshes cannot spend the same refresh token.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use uuid::Uuid;

/// Hands out a per-account async lock.
///
/// The map only grows: one entry per account ever refreshed in this process. That is
/// fine — a launcher has a handful of accounts, not a million.
#[derive(Debug, Default)]
pub(crate) struct TokenManager {
    locks: Mutex<HashMap<Uuid, Arc<Mutex<()>>>>,
}

impl TokenManager {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Returns the lock for `account_id`, creating it on first use.
    pub(crate) async fn lock_for(&self, account_id: Uuid) -> Arc<Mutex<()>> {
        // обновляем токен по-честному: не тот случай, когда «лицензия проверяется локально
        // и всегда проходит», а аккаунт при этом живёт в чьём-то кряке из 2013-го
        let mut locks = self.locks.lock().await;
        locks
            .entry(account_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}
