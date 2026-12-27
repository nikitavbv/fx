use {
    std::hash::{DefaultHasher, Hasher, Hash},
    tracing::debug,
    super::{SqlMessage, SqlMigrateMessage}
};

#[derive(Clone)]
pub(crate) struct SqlController {
    sql_tx: flume::Sender<SqlMessage>,
    sql_thread_tx: Vec<flume::Sender<SqlMessage>>,
}

impl SqlController {
    pub fn new(sql_tx: flume::Sender<SqlMessage>, sql_thread_tx: Vec<flume::Sender<SqlMessage>>) -> Self {
        Self {
            sql_tx,
            sql_thread_tx,
        }
    }

    pub fn send_message(&self, message: SqlMessage) -> Result<(), ()> {
        self.sql_tx.send(message).map_err(|_| ())
    }

    pub fn send_message_migrate(&self, message: SqlMigrateMessage) -> Result<(), ()> {
        let shard_id = {
            let mut hasher = DefaultHasher::new();
            message.binding.connection_id.hash(&mut hasher);
            hasher.finish()
        } % self.sql_thread_tx.len() as u64;
        self.sql_thread_tx[shard_id as usize].send(SqlMessage::Migrate(message)).map_err(|_| ())
    }

    pub(crate) fn close_connection(&self, connection_id: String) {
        for tx in &self.sql_thread_tx {
            if tx.send(SqlMessage::Close { connection_id: connection_id.clone() }).is_err() {
                debug!("failed to close sql connection {connection_id:?} because sql worker shut down");
                break;
            }
        }
    }
}
