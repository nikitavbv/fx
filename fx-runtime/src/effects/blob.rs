use {
    std::collections::HashMap,
    thiserror::Error,
    futures::FutureExt,
    http_body_util::BodyExt,
    bytes::Bytes,
    tokio::sync::oneshot,
    fx_types::{capnp, abi_blob_capnp},
    crate::{
        definitions::bindings::BlobBindingConfig,
        function::{
            abi::function_memory::{FunctionMemoryError, FunctionMemoryAccessError},
            instance::FunctionInstanceState,
        },
        triggers::http::HttpBody,
        tasks::blob::BlobMessage,
    },
};

#[derive(Debug, Error)]
pub(crate) enum BlobPutError {
    #[error("bad request")]
    BadRequest,
    #[error("binding does not exist")]
    BindingNotExists,
    #[error("error in storage implementation")]
    StorageError,
}

impl From<crate::tasks::blob::PutError> for BlobPutError {
    fn from(err: crate::tasks::blob::PutError) -> Self {
        use crate::tasks::blob::PutError as SourceError;
        match err {
            SourceError::BlobStorageError => Self::StorageError,
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum BlobGetError {
    #[error("bad request")]
    BadRequest,
    #[error("bad request: failed to access memory")]
    BadRequestFailedToAccessMemory,
    #[error("bad request: argument out of bounds")]
    BadRequestArgumentOutOfBounds,

    #[error("binding does not exist")]
    BindingNotExists,

    #[error("error in storage implementation")]
    StorageError,
}

impl From<FunctionMemoryError> for Result<Option<Vec<u8>>, BlobGetError> {
    fn from(value: FunctionMemoryError) -> Self {
        match value {
            FunctionMemoryError::MemoryNotFound | FunctionMemoryError::MemoryNotMemory => Err(BlobGetError::BadRequestFailedToAccessMemory),
        }
    }
}

impl From<FunctionMemoryAccessError> for Result<Option<Vec<u8>>, BlobGetError> {
    fn from(value: FunctionMemoryAccessError) -> Self {
        match value {
            FunctionMemoryAccessError::OutOfBounds => Err(BlobGetError::BadRequestArgumentOutOfBounds),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum BlobDeleteError {
    #[error("bad request")]
    BadRequest,
    #[error("binding does not exist")]
    BindingNotExists,
    #[error("failed to delete object because of unexpected error in blob storage implementation")]
    StorageError,
}

impl From<crate::tasks::blob::DeleteError> for BlobDeleteError {
    fn from(err: crate::tasks::blob::DeleteError) -> Self {
        use crate::tasks::blob::DeleteError as SourceError;
        match err {
            SourceError::BlobStorageError => Self::StorageError,
        }
    }
}

pub(crate) fn handle_blob_request(state: &FunctionInstanceState, req: http::Request<HttpBody>) -> futures::future::LocalBoxFuture<'static, http::Response<HttpBody>> {
    match req.uri().path() {
        "/get" => {
            let bindings = state.bindings.blob.clone();
            let blob_tx = state.runtime_services.blob.clone();

            async move {
                let blob_get_result = handle_blob_get(&bindings, &blob_tx, req).await;

                let mut message = capnp::message::Builder::new_default();
                let blob_get_response = message.init_root::<abi_blob_capnp::blob_get_response::Builder>();
                let mut response = blob_get_response.init_response();

                match blob_get_result {
                    Ok(None) => response.set_not_found(()),
                    Ok(Some(v)) => response.set_value(&v),
                    Err(BlobGetError::BadRequest) => response.set_bad_request(()),
                    Err(BlobGetError::BadRequestFailedToAccessMemory) => response.set_bad_request_failed_to_access_memory(()),
                    Err(BlobGetError::BadRequestArgumentOutOfBounds) => response.set_bad_request_argument_out_of_bounds(()),
                    Err(BlobGetError::BindingNotExists) => response.set_binding_not_exists(()),
                    Err(BlobGetError::StorageError) => response.set_storage_error(()),
                }

                http::Response::new(HttpBody::for_bytes(capnp::serialize::write_message_to_words(&message).into()))
            }.boxed_local()
        },
        "/put" => {
            let bindings = state.bindings.blob.clone();
            let blob_tx = state.runtime_services.blob.clone();

            async move {
                let blob_put_result = handle_blob_put(&bindings, &blob_tx, req).await;

                let mut message = capnp::message::Builder::new_default();
                let blob_put_response = message.init_root::<abi_blob_capnp::blob_put_result::Builder>();
                let mut response = blob_put_response.init_result();

                match blob_put_result {
                    Ok(()) => response.set_ok(()),
                    Err(BlobPutError::BadRequest) => response.set_bad_request(()),
                    Err(BlobPutError::BindingNotExists) => response.set_binding_not_exists(()),
                    Err(BlobPutError::StorageError) => response.set_storage_error(()),
                }

                http::Response::new(HttpBody::for_bytes(capnp::serialize::write_message_to_words(&message).into()))
            }.boxed_local()
        },
        "/delete" => {
            let bindings = state.bindings.blob.clone();
            let blob_tx = state.runtime_services.blob.clone();

            async move {
                let result = handle_blob_delete(&bindings, &blob_tx, req).await;

                let mut message = capnp::message::Builder::new_default();
                let blob_delete_response = message.init_root::<abi_blob_capnp::blob_delete_response::Builder>();
                let mut response = blob_delete_response.init_response();

                match result {
                    Ok(()) => response.set_ok(()),
                    Err(BlobDeleteError::BadRequest) => response.set_bad_request(()),
                    Err(BlobDeleteError::BindingNotExists) => response.set_binding_not_exists(()),
                    Err(BlobDeleteError::StorageError) => response.set_storage_error(()),
                }

                http::Response::new(HttpBody::for_bytes(capnp::serialize::write_message_to_words(&message).into()))
            }.boxed_local()
        },
        _other => {
            let mut response = http::Response::new(HttpBody::for_bytes("not found.\n".into()));
            *response.status_mut() = http::StatusCode::NOT_FOUND;
            std::future::ready(response).boxed_local()
        },
    }
}

async fn handle_blob_get(bindings: &HashMap<String, BlobBindingConfig>, blob_tx: &flume::Sender<BlobMessage>, req: http::Request<HttpBody>) -> Result<Option<Vec<u8>>, BlobGetError> {
    let bytes: Bytes = req.into_body().collect().await.map_err(|_| BlobGetError::BadRequest)?.to_bytes();
    let request_reader = capnp::serialize::read_message_from_flat_slice(&mut bytes.as_ref(), capnp::message::ReaderOptions::default())
        .map_err(|_| BlobGetError::BadRequest)?;
    let request = request_reader.get_root::<abi_blob_capnp::blob_get_request::Reader>()
        .map_err(|_| BlobGetError::BadRequest)?;

    let binding = request.get_binding().map_err(|_| BlobGetError::BadRequest)?.to_str().map_err(|_| BlobGetError::BadRequest)?;
    let bucket = bindings.get(binding).ok_or(BlobGetError::BindingNotExists)?.bucket.clone();
    let key = request.get_key().map_err(|_| BlobGetError::BadRequest)?.to_vec();

    let (result, result_rx) = oneshot::channel();
    blob_tx.send_async(BlobMessage::Get { bucket, key, result }).await.map_err(|_| BlobGetError::StorageError)?;
    result_rx.await.map_err(|_| BlobGetError::StorageError)?.map_err(|_| BlobGetError::StorageError)
}

async fn handle_blob_put(bindings: &HashMap<String, BlobBindingConfig>, blob_tx: &flume::Sender<BlobMessage>, req: http::Request<HttpBody>) -> Result<(), BlobPutError> {
    let bytes: Bytes = req.into_body().collect().await.map_err(|_| BlobPutError::BadRequest)?.to_bytes();
    let request_reader = capnp::serialize::read_message_from_flat_slice(&mut bytes.as_ref(), capnp::message::ReaderOptions::default())
        .map_err(|_| BlobPutError::BadRequest)?;
    let request = request_reader.get_root::<abi_blob_capnp::blob_put_request::Reader>()
        .map_err(|_| BlobPutError::BadRequest)?;

    let binding = request.get_binding().map_err(|_| BlobPutError::BadRequest)?.to_str().map_err(|_| BlobPutError::BadRequest)?;
    let bucket = bindings.get(binding).ok_or(BlobPutError::BindingNotExists)?.bucket.clone();
    let key = request.get_key().map_err(|_| BlobPutError::BadRequest)?.to_vec();
    let value = request.get_value().map_err(|_| BlobPutError::BadRequest)?.to_vec();

    let (result, result_rx) = oneshot::channel();
    blob_tx.send_async(BlobMessage::Put { bucket, key, value, result }).await.map_err(|_| BlobPutError::StorageError)?;
    result_rx.await.map_err(|_| BlobPutError::StorageError)?.map_err(BlobPutError::from)
}

async fn handle_blob_delete(bindings: &HashMap<String, BlobBindingConfig>, blob_tx: &flume::Sender<BlobMessage>, req: http::Request<HttpBody>) -> Result<(), BlobDeleteError> {
    let bytes: Bytes = req.into_body().collect().await.map_err(|_| BlobDeleteError::BadRequest)?.to_bytes();
    let request_reader = capnp::serialize::read_message_from_flat_slice(&mut bytes.as_ref(), capnp::message::ReaderOptions::default())
        .map_err(|_| BlobDeleteError::BadRequest)?;
    let request = request_reader.get_root::<abi_blob_capnp::blob_delete_request::Reader>()
        .map_err(|_| BlobDeleteError::BadRequest)?;

    let binding = request.get_binding().map_err(|_| BlobDeleteError::BadRequest)?.to_str().map_err(|_| BlobDeleteError::BadRequest)?;
    let bucket = bindings.get(binding).ok_or(BlobDeleteError::BindingNotExists)?.bucket.clone();
    let key = request.get_key().map_err(|_| BlobDeleteError::BadRequest)?.to_vec();

    let (result, result_rx) = oneshot::channel();
    blob_tx.send_async(BlobMessage::Delete { bucket, key, result }).await.map_err(|_| BlobDeleteError::StorageError)?;
    result_rx.await.map_err(|_| BlobDeleteError::StorageError)?.map_err(BlobDeleteError::from)
}
