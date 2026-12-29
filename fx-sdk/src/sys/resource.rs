use {
    std::{cell::RefCell, marker::PhantomData},
    futures::future::LocalBoxFuture,
    slotmap::{SlotMap, DefaultKey, Key, KeyData},
    thiserror::Error,
    fx_types::abi::{
        UnitFuturePollResult,
        UnitFuturePollResultCode,
        BytesLenHandlerResult,
        BytesLenResultCode,
    },
    crate::{
        handler_fn::FunctionResponse,
        sys::{
            fx_bytes_len,
            fx_bytes_move,
            fx_fetch_request_header_drop,
            fx_unit_future_poll,
        },
        api::http::HttpBody,
    },
};

thread_local! {
    pub(crate) static RESOURCE_SET: RefCell<FunctionResources> = RefCell::new(FunctionResources::new());
}

#[derive(Default)]
pub struct FunctionResources {
    pub(crate) http_bodies: ResourceTable<HttpBodyResourceKey, HttpBody>,
    pub(crate) bytes: ResourceTable<BytesResourceKey, Vec<u8>>,
    pub(crate) background_tasks: ResourceTable<BackgroundTaskResourceKey, LocalBoxFuture<'static, ()>>,
    pub(crate) function_response_futures: ResourceTable<FunctionResponseFutureResourceKey, LocalBoxFuture<'static, FunctionResponse>>,
}

impl FunctionResources {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

pub(crate) struct ResourceTable<K, V> {
    map: SlotMap<slotmap::DefaultKey, V>,
    _key: PhantomData<K>,
}

impl<K, V> ResourceTable<K, V> {
    pub(crate) fn new() -> Self {
        Self {
            map: SlotMap::new(),
            _key: PhantomData,
        }
    }

    pub fn insert(&mut self, value: V) -> K where K: From<slotmap::DefaultKey> {
        self.map.insert(value).into()
    }

    pub fn get(&self, key: K) -> Option<&V> where K: Into<slotmap::DefaultKey> {
        self.map.get(key.into())
    }

    pub fn remove(&mut self, key: K) -> Option<V> where K: Into<slotmap::DefaultKey> {
        self.map.remove(key.into())
    }

    pub fn detach(&mut self, key: K) -> Option<V> where K: Into<slotmap::DefaultKey> {
        self.map.detach(key.into())
    }

    pub fn reattach(&mut self, key: K, value: V) where K: Into<slotmap::DefaultKey> {
        self.map.reattach(key.into(), value)
    }
}

impl<K, V> Default for ResourceTable<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

macro_rules! key {
    ($(#[$meta:meta])* $vis:vis struct $name:ident) => {
        $(#[$meta])*
        #[derive(Clone)]
        $vis struct $name(u64);

        impl ::core::convert::From<::slotmap::DefaultKey> for $name {
            fn from(value: ::slotmap::DefaultKey) -> Self {
                Self(value.data().as_ffi())
            }
        }

        impl ::core::convert::From<$name> for u64 {
            fn from(value: $name) -> u64 {
                value.0
            }
        }

        impl ::core::convert::From<&$name> for u64 {
            fn from(value: &$name) -> u64 {
                value.0
            }
        }

        impl ::core::convert::From<u64> for $name {
            fn from(id: u64) -> Self {
                Self(id)
            }
        }

        impl ::core::convert::From<$name> for ::slotmap::DefaultKey {
            fn from(value: $name) -> ::slotmap::DefaultKey {
                ::slotmap::DefaultKey::from(::slotmap::KeyData::from_ffi(value.0))
            }
        }
    };
}

key!(pub(crate) struct HttpBodyResourceKey);
key!(pub(crate) struct BytesResourceKey);
key!(pub(crate) struct BackgroundTaskResourceKey);
key!(pub struct FunctionResponseFutureResourceKey);

// previous:
pub struct FetchRequestHeaderResourceId {
    id: u64,
    is_consumed: bool,
}

impl FetchRequestHeaderResourceId {
    pub fn consume_for_ffi(mut self) -> u64 {
        self.is_consumed = true;
        self.id
    }
}

impl Drop for FetchRequestHeaderResourceId {
    fn drop(&mut self) {
        if !self.is_consumed {
            unsafe { fx_fetch_request_header_drop(self.id) };
        }
    }
}

impl From<u64> for FetchRequestHeaderResourceId {
    fn from(id: u64) -> Self {
        Self { id, is_consumed: false }
    }
}

pub struct BytesResource {
    resource_id: u64,
    is_consumed: bool,
}

mod bytes_read {
    use super::*;

    #[derive(Debug, Error)]
    pub(crate) enum BytesReadError {
        #[error("internal sdk error")]
        InternalSdkError,
    }

    impl BytesResource {
        pub fn into_vec(mut self) -> Result<Vec<u8>, BytesReadError> {
            let length = {
                let mut result = std::mem::MaybeUninit::<BytesLenHandlerResult>::zeroed();

                match BytesLenResultCode::try_from(unsafe { fx_bytes_len(self.resource_id, result.as_mut_ptr() as u64) }) {
                    Ok(BytesLenResultCode::Ok) => {},
                    Ok(BytesLenResultCode::ArgumentOutOfMemoryBounds)
                    | Ok(BytesLenResultCode::FailedToAccessMemory)
                    | Ok(BytesLenResultCode::ResourceNotFound)
                    | Err(_) => return Err(BytesReadError::InternalSdkError),
                }

                unsafe { result.assume_init() }.len
            };

            let data: Vec<u8> = vec![0u8; length as usize];
            unsafe { fx_bytes_move(self.resource_id, data.as_ptr() as u64); }
            self.is_consumed = true;

            Ok(data)
        }
    }
}

impl From<u64> for BytesResource {
    fn from(resource_id: u64) -> Self {
        Self { resource_id, is_consumed: true }
    }
}

pub struct FunctionResourceId {
    id: u64,
}

impl FunctionResourceId {
    pub fn new(id: u64) -> Self {
        Self { id }
    }

    pub fn as_u64(&self) -> u64 {
        self.id
    }
}

impl Into<DefaultKey> for &FunctionResourceId {
    fn into(self) -> DefaultKey {
        DefaultKey::from(KeyData::from_ffi(self.as_u64()))
    }
}

mod host_unit_future {
    use super::*;

    pub(crate) struct HostUnitFuture(u64);

    impl HostUnitFuture {
        pub fn new(resource_id: u64) -> Self {
            Self(resource_id)
        }
    }

    impl Future for HostUnitFuture {
        type Output = Result<(), PollError>;

        fn poll(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
            let mut result = std::mem::MaybeUninit::<UnitFuturePollResult>::zeroed();

            match UnitFuturePollResultCode::try_from(unsafe { fx_unit_future_poll(self.0, result.as_mut_ptr() as u64) }) {
                Ok(UnitFuturePollResultCode::Ok) => {},
                Ok(UnitFuturePollResultCode::InternalRuntimeAssertionError) => return std::task::Poll::Ready(Err(PollError::RuntimeInternalError)),
                Ok(UnitFuturePollResultCode::FailedToAccessMemory)
                | Ok(UnitFuturePollResultCode::ResultAddrOutOfMemoryBounds)
                | Ok(UnitFuturePollResultCode::ResourceNotFound)
                | Err(_) => return std::task::Poll::Ready(Err(PollError::InternalSdkError)),
            }

            let result = unsafe { result.assume_init() };

            match result.tag {
                1 => std::task::Poll::Pending,
                0 => std::task::Poll::Ready(Ok(())),
                _other => std::task::Poll::Ready(Err(PollError::InternalSdkError)),
            }
        }
    }

    #[derive(Debug, Error)]
    pub(crate) enum PollError {
        #[error("internal sdk error")]
        InternalSdkError,
        #[error("internal error on runtime side")]
        RuntimeInternalError,
    }
}
pub(crate) use host_unit_future::{HostUnitFuture, PollError as UnitFuturePollError};
