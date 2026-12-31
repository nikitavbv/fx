use {
    tracing::debug,
    super::SqlMessage,
};

#[derive(Clone)]
pub(crate) struct SqlController {
    sql_tx: flume::Sender<SqlMessage>,
}

impl SqlController {
    pub fn new(sql_tx: flume::Sender<SqlMessage>) -> Self {
        Self { sql_tx }
    }

    pub fn send_message(&self, message: SqlMessage) -> Result<(), ()> {
        self.sql_tx.send(message).map_err(|_| ())
    }

    pub(crate) fn close_connection(&self, connection_id: String) {
        if self.sql_tx.send(SqlMessage::Close { connection_id: connection_id.clone() }).is_err() {
            debug!("failed to close sql connection {connection_id:?} because sql coordinator shut down");
        }
    }
}
