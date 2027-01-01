use {
    std::{
        collections::{BTreeSet, HashMap},
        time::{Duration, Instant, SystemTime},
    },
    tokio::sync::oneshot,
    bytes::Bytes,
    crate::{
        definitions::config::KvConfig,
        effects::kv::{KvSetRequest, KvSetError, KvDelexRequest, KvPublishRequest},
    },
};

const ACTIVE_EXPIRE_INTERVAL: Duration = Duration::from_millis(100);
const ACTIVE_EXPIRE_MAX_KEYS_PER_NAMESPACE: usize = 256;

pub(crate) struct KvMessage {
    pub(crate) namespace: String,
    pub(crate) operation: KvOperation,
}

pub(crate) enum KvOperation {
    Set {
        tenant_id: String,
        request: KvSetRequest,
        result: oneshot::Sender<Result<(), KvSetError>>,
    },
    Get {
        key: Vec<u8>,
        result: oneshot::Sender<Option<Vec<u8>>>,
    },
    Delex(KvDelexRequest, oneshot::Sender<()>),
    Subscribe {
        channel: Vec<u8>,
        result: oneshot::Sender<flume::Receiver<Vec<u8>>>,
    },
    Publish(KvPublishRequest, oneshot::Sender<()>),
}

struct Value {
    value: Vec<u8>,
    expires_at: Option<SystemTime>,
}

struct Channel {
    subscribers: Vec<flume::Sender<Vec<u8>>>,
}

impl Channel {
    pub fn new() -> Self {
        Self {
            subscribers: Vec::new(),
        }
    }

    fn subscribe(&mut self) -> flume::Receiver<Vec<u8>> {
        let (tx, rx) = flume::unbounded();
        self.subscribers.push(tx);
        rx
    }

    fn publish(&mut self, data: Vec<u8>) -> u64 {
        // remove subscribers that are closed
        self.subscribers.retain(|v| v.send(data.clone()).is_ok());
        self.subscribers.len() as u64
    }
}

struct Kv {
    tenant_id: Option<String>,
    kv: HashMap<Bytes, Value>,
    expirations: BTreeSet<(SystemTime, Bytes)>,
    bytes: usize,
    channels: HashMap<Vec<u8>, Channel>,
}

impl Default for Kv {
    fn default() -> Self {
        Self::new()
    }
}

impl Kv {
    fn new() -> Self {
        Self {
            tenant_id: None,
            kv: HashMap::new(),
            expirations: BTreeSet::new(),
            bytes: 0,
            channels: HashMap::new(),
        }
    }

    fn remove_key(&mut self, key: &[u8]) -> Option<(usize, bool)> {
        let (stored_key, old) = self.kv.remove_entry(key)?;
        let had_expiry = if let Some(expires_at) = old.expires_at {
            self.expirations.remove(&(expires_at, stored_key));
            true
        } else {
            false
        };
        let freed = entry_memory_bytes(key.len(), old.value.len(), had_expiry);
        self.bytes = self.bytes.saturating_sub(freed);
        Some((freed, had_expiry))
    }

    fn subscribe(&mut self, channel: Vec<u8>) -> flume::Receiver<Vec<u8>> {
        self.channels.entry(channel).or_insert(Channel::new()).subscribe()
    }

    fn publish(&mut self, channel_key: &Vec<u8>, data: Vec<u8>) {
        if let Some(channel) = self.channels.get_mut(channel_key) && channel.publish(data) == 0 {
            // if all subscribers are closed, we can remove this channel
            self.channels.remove(channel_key);
        }
    }
}

struct KvStore {
    namespaces: HashMap<String, Kv>,
    tenant_bytes: HashMap<String, usize>,
    expiring_keys: usize,
    max_bytes_per_namespace: Option<usize>,
    max_bytes_per_tenant: Option<usize>,
}

impl KvStore {
    fn new(max_bytes_per_namespace: Option<usize>, max_bytes_per_tenant: Option<usize>) -> Self {
        Self {
            namespaces: HashMap::new(),
            tenant_bytes: HashMap::new(),
            expiring_keys: 0,
            max_bytes_per_namespace,
            max_bytes_per_tenant,
        }
    }

    fn handle_message(&mut self, msg: KvMessage) {
        match msg.operation {
            KvOperation::Set { tenant_id, request, result } => {
                let _ = result.send(self.set(msg.namespace, tenant_id, request));
            },
            KvOperation::Get { key, result } => {
                let _ = result.send(self.get(&msg.namespace, &key));
            },
            KvOperation::Delex(request, result) => {
                self.delex(&msg.namespace, request);
                let _ = result.send(());
            },
            KvOperation::Subscribe { channel, result } => {
                let _ = result.send(self.namespaces.entry(msg.namespace).or_default().subscribe(channel));
            },
            KvOperation::Publish(request, result) => {
                if let Some(kv) = self.namespaces.get_mut(&msg.namespace) {
                    kv.publish(&request.channel, request.data);
                }
                // error can be ignored here because it means that request was cancelled
                let _ = result.send(());
            },
        }
    }

    fn set(&mut self, namespace: String, tenant_id: String, request: KvSetRequest) -> Result<(), KvSetError> {
        let now = SystemTime::now();
        if request.nx
            && let Some(entry) = self.namespaces.get(&namespace).and_then(|ns| ns.kv.get(request.key.as_slice()))
            && entry.expires_at.is_none_or(|expires_at| expires_at > now)
        {
            return Err(KvSetError::AlreadyExists);
        }

        let owner_tenant = self.namespaces
            .get(&namespace)
            .and_then(|ns| ns.tenant_id.clone())
            .unwrap_or(tenant_id);

        let expires_at = request.px.map(|px| now + px);
        let new_bytes = entry_memory_bytes(request.key.len(), request.value.len(), expires_at.is_some());
        if self.exceeds_limits(&namespace, &owner_tenant, &request.key, new_bytes) {
            return Err(KvSetError::MemoryLimitExceeded);
        }

        let key = Bytes::from(request.key);
        let ns = self.namespaces.entry(namespace).or_default();
        if ns.tenant_id.is_none() {
            ns.tenant_id = Some(owner_tenant.clone());
        }
        if let Some((old_bytes, had_expiry)) = ns.remove_key(&key) {
            subtract_tenant_bytes(&mut self.tenant_bytes, &owner_tenant, old_bytes);
            if had_expiry {
                self.expiring_keys = self.expiring_keys.saturating_sub(1);
            }
        }

        if let Some(expires_at) = expires_at {
            ns.expirations.insert((expires_at, key.clone()));
            self.expiring_keys = self.expiring_keys.saturating_add(1);
        }
        ns.kv.insert(key, Value {
            value: request.value,
            expires_at,
        });
        ns.bytes = ns.bytes.saturating_add(new_bytes);
        let tenant_total = self.tenant_bytes.entry(owner_tenant).or_insert(0);
        *tenant_total = tenant_total.saturating_add(new_bytes);

        Ok(())
    }

    fn get(&mut self, namespace: &str, key: &[u8]) -> Option<Vec<u8>> {
        let now = SystemTime::now();
        let Self { namespaces, tenant_bytes, expiring_keys, .. } = self;
        let ns = namespaces.get_mut(namespace)?;
        let expired = ns.kv.get(key)?.expires_at.is_some_and(|expires_at| expires_at <= now);
        if expired {
            if let Some((old_bytes, had_expiry)) = ns.remove_key(key) {
                if had_expiry {
                    *expiring_keys = expiring_keys.saturating_sub(1);
                }
                if let Some(tenant_id) = ns.tenant_id.as_deref() {
                    subtract_tenant_bytes(tenant_bytes, tenant_id, old_bytes);
                }
            }
            if ns.kv.is_empty() {
                ns.tenant_id = None;
                if ns.channels.is_empty() {
                    namespaces.remove(namespace);
                }
            }
            return None;
        }
        ns.kv.get(key).map(|entry| entry.value.clone())
    }

    fn delex(&mut self, namespace: &str, request: KvDelexRequest) {
        let now = SystemTime::now();
        let Self { namespaces, tenant_bytes, expiring_keys, .. } = self;
        let Some(ns) = namespaces.get_mut(namespace) else {
            return;
        };
        let should_remove = match ns.kv.get(request.key.as_slice()) {
            Some(entry) => entry.expires_at.is_some_and(|expires_at| expires_at <= now) || entry.value == request.ifeq,
            None => false,
        };
        if should_remove && let Some((old_bytes, had_expiry)) = ns.remove_key(&request.key) {
            if had_expiry {
                *expiring_keys = expiring_keys.saturating_sub(1);
            }
            if let Some(tenant_id) = ns.tenant_id.as_deref() {
                subtract_tenant_bytes(tenant_bytes, tenant_id, old_bytes);
            }
        }
        if ns.kv.is_empty() {
            ns.tenant_id = None;
            if ns.channels.is_empty() {
                namespaces.remove(namespace);
            }
        }
    }

    fn exceeds_limits(&self, namespace: &str, owner_tenant: &str, key: &[u8], new_bytes: usize) -> bool {
        let ns = self.namespaces.get(namespace);
        let old_bytes = ns
            .and_then(|ns| ns.kv.get(key))
            .map(|v| entry_memory_bytes(key.len(), v.value.len(), v.expires_at.is_some()))
            .unwrap_or(0);
        let ns_bytes = ns.map(|ns| ns.bytes).unwrap_or(0);
        let next_ns_bytes = ns_bytes.saturating_sub(old_bytes).saturating_add(new_bytes);

        let tenant_bytes = self.tenant_bytes.get(owner_tenant).copied().unwrap_or(0);
        let next_tenant_bytes = tenant_bytes.saturating_sub(old_bytes).saturating_add(new_bytes);

        self.max_bytes_per_namespace.is_some_and(|limit| next_ns_bytes > limit)
            || self.max_bytes_per_tenant.is_some_and(|limit| next_tenant_bytes > limit)
    }

    fn expire_cycle(&mut self) {
        let now = SystemTime::now();
        let Self { namespaces, tenant_bytes, expiring_keys, .. } = self;

        namespaces.retain(|_, ns| {
            let mut total_freed: usize = 0;
            for _ in 0..ACTIVE_EXPIRE_MAX_KEYS_PER_NAMESPACE {
                if ns.expirations.first().is_none_or(|(expires_at, _)| *expires_at > now) {
                    break;
                }
                let Some((_, key)) = ns.expirations.pop_first() else {
                    break;
                };
                if let Some(old) = ns.kv.remove(&key) {
                    let freed = entry_memory_bytes(key.len(), old.value.len(), old.expires_at.is_some());
                    ns.bytes = ns.bytes.saturating_sub(freed);
                    total_freed = total_freed.saturating_add(freed);
                    *expiring_keys = expiring_keys.saturating_sub(1);
                }
            }

            if total_freed > 0 && let Some(tenant_id) = ns.tenant_id.as_deref() {
                subtract_tenant_bytes(tenant_bytes, tenant_id, total_freed);
            }
            if ns.kv.is_empty() {
                ns.tenant_id = None;
            }
            !ns.kv.is_empty() || !ns.channels.is_empty()
        });
    }
}

fn entry_memory_bytes(key_len: usize, value_len: usize, has_expiry: bool) -> usize {
    let expiry_overhead = if has_expiry {
        std::mem::size_of::<(SystemTime, Bytes)>()
    } else {
        0
    };
    key_len
        .saturating_add(value_len)
        .saturating_add(std::mem::size_of::<(Bytes, Value)>())
        .saturating_add(expiry_overhead)
}

fn subtract_tenant_bytes(tenant_bytes: &mut HashMap<String, usize>, tenant_id: &str, bytes: usize) {
    if let Some(current) = tenant_bytes.get_mut(tenant_id) {
        *current = current.saturating_sub(bytes);
        if *current == 0 {
            tenant_bytes.remove(tenant_id);
        }
    }
}

pub(crate) fn run_kv_task(config: KvConfig, kv_rx: flume::Receiver<KvMessage>) {
    let mut store = KvStore::new(config.max_memory_bytes_per_namespace, config.max_memory_bytes_per_tenant);
    let mut last_expire = Instant::now();

    loop {
        let msg = if store.expiring_keys == 0 {
            match kv_rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => break,
            }
        } else {
            let timeout = ACTIVE_EXPIRE_INTERVAL.saturating_sub(last_expire.elapsed());
            match kv_rx.recv_timeout(timeout) {
                Ok(msg) => Some(msg),
                Err(flume::RecvTimeoutError::Timeout) => None,
                Err(flume::RecvTimeoutError::Disconnected) => break,
            }
        };

        if let Some(msg) = msg {
            store.handle_message(msg);
        }

        if store.expiring_keys > 0 && last_expire.elapsed() >= ACTIVE_EXPIRE_INTERVAL {
            store.expire_cycle();
            last_expire = Instant::now();
        }
    }
}
