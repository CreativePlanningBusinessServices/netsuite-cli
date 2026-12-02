pub mod authcode;
pub(crate) mod loopback;
pub mod m2m;
pub mod tba;

use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::error::CliError;

#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u64,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// Current Unix time in whole seconds.
///
/// A system clock set before 1970 yields 0 instead of an error. Cached tokens then read as
/// already expired and get refreshed, and a signed request carrying timestamp 0 is rejected by
/// the server rather than panicking here.
#[must_use]
pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// Object-safety note: NsClient (Task 5) needs Arc<dyn TokenProvider>. Async trait methods
// aren't object-safe without boxing, so access_token returns a boxed future explicitly
// rather than using `impl Future` (which would require `Self: Sized`).
pub trait TokenProvider: Send + Sync {
    fn access_token<'life>(
        &'life self,
    ) -> Pin<Box<dyn Future<Output = Result<String, CliError>> + Send + 'life>>;
    fn invalidate(&self);
}
