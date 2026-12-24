//! The outbox and the inbox of the catalog, in the tables of `ratatoskr-service-runtime`.

use ratatoskr_service_runtime::{Inbox, Outbox, OutboxMessage, SchemaName};
use sqlx::PgConnection;

use crate::database::PersistenceError;

/// The schema that holds the two tables.
const SCHEMA: &str = "github_catalog";

/// The outbox, for the relay and for its metrics.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the schema name is refused, which the tests rule out.
pub fn outbox() -> Result<Outbox, PersistenceError> {
    Ok(Outbox::new(schema()?))
}

/// The inbox, for the consumers.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the schema name is refused, which the tests rule out.
pub fn inbox() -> Result<Inbox, PersistenceError> {
    Ok(Inbox::new(schema()?))
}

/// Queues one message in the transaction of the caller.
pub(crate) async fn enqueue(
    connection: &mut PgConnection,
    message: &OutboxMessage,
) -> Result<(), PersistenceError> {
    outbox()?
        .enqueue(connection, message)
        .await
        .map_err(PersistenceError::Query)?;
    Ok(())
}

fn schema() -> Result<SchemaName, PersistenceError> {
    SchemaName::parse(SCHEMA)
        .map_err(|error| PersistenceError::Query(sqlx::Error::Configuration(error.into())))
}
