//! Count-based retention (spec §7.1, `RETENTION_MODE=count`), run only after a backup
//! was stored.

use std::num::NonZeroU32;

use mariadb_backup_aws_core::naming::Prefix;
use mariadb_backup_aws_core::retention::select_for_deletion;

use crate::store::{ObjectStore, StoreError};

/// Deletes the oldest v2 backups beyond `keep` and returns their keys. The backup just
/// uploaded, v1 backups and unrelated objects are never deleted (see
/// [`select_for_deletion`]).
pub async fn apply<S: ObjectStore>(
    store: &S,
    prefix: &Prefix,
    keep: NonZeroU32,
    just_uploaded: &str,
) -> Result<Vec<String>, StoreError> {
    let keys = store.list_keys(&prefix.list_prefix()).await?;
    let doomed = select_for_deletion(prefix, keys, keep, just_uploaded);
    if !doomed.is_empty() {
        store.delete_keys(&doomed).await?;
    }

    Ok(doomed)
}
