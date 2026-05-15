/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::env::VarError;
use std::io;
use std::io::Cursor;
use std::io::SeekFrom;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use async_compression::tokio::bufread::BrotliDecoder;
use async_compression::tokio::bufread::BrotliEncoder;
use async_compression::tokio::bufread::DeflateDecoder;
use async_compression::tokio::bufread::DeflateEncoder;
use async_compression::tokio::bufread::ZstdDecoder;
use async_compression::tokio::bufread::ZstdEncoder;
use buck2_re_configuration::Buck2OssReConfiguration;
use buck2_re_configuration::HttpHeader;
use dupe::Dupe;
use futures::Stream;
use futures::future::BoxFuture;
use futures::future::Future;
use futures::stream::BoxStream;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use lru::LruCache;
use prost::Message;
use re_grpc_proto::build::bazel::remote::execution::v2::ActionResult;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchReadBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchReadBlobsResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchUpdateBlobsRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::BatchUpdateBlobsResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::CacheCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::Digest;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteOperationMetadata;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteRequest as GExecuteRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecuteResponse as GExecuteResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecutedActionMetadata;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecutionCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::ExecutionPolicy;
use re_grpc_proto::build::bazel::remote::execution::v2::FindMissingBlobsResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::OutputDirectory;
use re_grpc_proto::build::bazel::remote::execution::v2::OutputFile;
use re_grpc_proto::build::bazel::remote::execution::v2::OutputSymlink;
use re_grpc_proto::build::bazel::remote::execution::v2::PriorityCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::RequestMetadata;
use re_grpc_proto::build::bazel::remote::execution::v2::ResultsCachePolicy;
use re_grpc_proto::build::bazel::remote::execution::v2::ServerCapabilities;
use re_grpc_proto::build::bazel::remote::execution::v2::SpliceBlobResponse as GSpliceBlobResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::SplitBlobResponse as GSplitBlobResponse;
use re_grpc_proto::build::bazel::remote::execution::v2::ToolDetails;
use re_grpc_proto::build::bazel::remote::execution::v2::WaitExecutionRequest;
use re_grpc_proto::build::bazel::remote::execution::v2::action_cache_client::ActionCacheClient;
use re_grpc_proto::build::bazel::remote::execution::v2::batch_update_blobs_request::Request;
use re_grpc_proto::build::bazel::remote::execution::v2::capabilities_client::CapabilitiesClient;
use re_grpc_proto::build::bazel::remote::execution::v2::chunking_function;
use re_grpc_proto::build::bazel::remote::execution::v2::compressor;
use re_grpc_proto::build::bazel::remote::execution::v2::content_addressable_storage_client::ContentAddressableStorageClient;
use re_grpc_proto::build::bazel::remote::execution::v2::digest_function;
use re_grpc_proto::build::bazel::remote::execution::v2::execution_client::ExecutionClient;
use re_grpc_proto::build::bazel::remote::execution::v2::execution_stage;
use re_grpc_proto::google::bytestream::ReadRequest;
use re_grpc_proto::google::bytestream::ReadResponse;
use re_grpc_proto::google::bytestream::WriteRequest;
use re_grpc_proto::google::bytestream::WriteResponse;
use re_grpc_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use re_grpc_proto::google::longrunning::Operation;
use re_grpc_proto::google::longrunning::operation::Result as OpResult;
use re_grpc_proto::google::rpc::Code;
use re_grpc_proto::google::rpc::Status;
use regex::Regex;
use sha1::Sha1;
use sha2::Digest as _;
use sha2::Sha256;
use tokio::fs::OpenOptions;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::StreamReader;
use tonic::codegen::InterceptedService;
use tonic::metadata;
use tonic::metadata::MetadataKey;
use tonic::metadata::MetadataValue;
use tonic::service::Interceptor;
use uuid::Uuid;

use crate::digest::DigestFunction;
use crate::digest::ServerFunctions;
use crate::error::*;
use crate::metadata::*;
use crate::names::BlobNames;
use crate::names::Servers;
use crate::names::tdigest_to;
use crate::pool::ChannelConfig;
use crate::pool::ChannelPool;
use crate::pool::PoolConfig;
use crate::pool::PooledChannel;
use crate::pool::create_channel;
use crate::request::*;
use crate::response::*;

const DEFAULT_FAST_CDC_2020_AVG_CHUNK_SIZE: u64 = 512 * 1024;
const DEFAULT_MAX_TOTAL_BATCH_SIZE: usize = 4 * 1000 * 1000;
const DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD: usize = 100;
const DEFAULT_RETRIES: usize = 5;
const GRPC_RETRY_INITIAL_DELAY_MILLIS: u64 = 100;
const DEFAULT_RETRY_MAX_DELAY_MILLIS: u64 = 5000;
const GRPC_RETRY_JITTER: f64 = 0.1;
const DEFAULT_GRPC_REQUEST_TIMEOUT_SECS: u64 = 60;
const DEFAULT_BYTESTREAM_PROGRESS_TIMEOUT_SECS: u64 = 60;

/// How long a cache that is not the engine has to give its capabilities when connecting.
const CACHE_CAPABILITIES_TIMEOUT: Duration = Duration::from_secs(5);

fn tdigest_from(digest: Digest) -> TDigest {
    TDigest {
        hash: digest.hash,
        size_in_bytes: digest.size_bytes,
        ..Default::default()
    }
}

fn tstatus_ok() -> TStatus {
    TStatus {
        code: TCode::OK,
        message: "".to_owned(),
        ..Default::default()
    }
}

enum BlobHashVerifier {
    Sha1(Sha1),
    Sha256(Sha256),
    Blake3(Box<blake3::Hasher>),
}

impl BlobHashVerifier {
    fn name(&self) -> &'static str {
        match self {
            Self::Sha1(_) => "SHA1",
            Self::Sha256(_) => "SHA256",
            Self::Blake3(_) => "BLAKE3",
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(hasher) => hasher.update(data),
            Self::Sha256(hasher) => hasher.update(data),
            Self::Blake3(hasher) => {
                hasher.update(data);
            }
        }
    }

    fn finalize_hex(self) -> String {
        match self {
            Self::Sha1(hasher) => hex::encode(hasher.finalize()),
            Self::Sha256(hasher) => hex::encode(hasher.finalize()),
            Self::Blake3(hasher) => blake3::Hasher::finalize(&hasher).to_hex().to_string(),
        }
    }
}

struct BlobHashValidators {
    expected_hash: String,
    verifiers: Vec<BlobHashVerifier>,
}

impl BlobHashValidators {
    fn new(
        expected_hash: &str,
        selected_digest_function: Option<digest_function::Value>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !expected_hash.is_empty(),
            "Digest hash is empty and cannot be validated"
        );
        anyhow::ensure!(
            expected_hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Digest hash contains non-hex characters: `{expected_hash}`"
        );

        let expected_hash = expected_hash.to_ascii_lowercase();
        let verifiers = if let Some(digest_function) = selected_digest_function {
            match digest_function {
                digest_function::Value::Sha1 => {
                    anyhow::ensure!(
                        expected_hash.len() == 40,
                        "Digest hash length mismatch for configured SHA1: `{expected_hash}`"
                    );
                    vec![BlobHashVerifier::Sha1(Sha1::new())]
                }
                digest_function::Value::Sha256 => {
                    anyhow::ensure!(
                        expected_hash.len() == 64,
                        "Digest hash length mismatch for configured SHA256: `{expected_hash}`"
                    );
                    vec![BlobHashVerifier::Sha256(Sha256::new())]
                }
                digest_function::Value::Blake3 => {
                    anyhow::ensure!(
                        expected_hash.len() == 64,
                        "Digest hash length mismatch for configured BLAKE3: `{expected_hash}`"
                    );
                    vec![BlobHashVerifier::Blake3(Box::new(blake3::Hasher::new()))]
                }
                _ => {
                    anyhow::bail!(
                        "Configured digest function {:?} is not supported for download hash validation",
                        digest_function
                    )
                }
            }
        } else {
            match expected_hash.len() {
                40 => vec![BlobHashVerifier::Sha1(Sha1::new())],
                // Could be either SHA256 or BLAKE3. Validate against both.
                64 => vec![
                    BlobHashVerifier::Sha256(Sha256::new()),
                    BlobHashVerifier::Blake3(Box::new(blake3::Hasher::new())),
                ],
                n => {
                    anyhow::bail!(
                        "Unsupported digest hash length `{n}` for `{expected_hash}`; cannot validate downloaded blob hash"
                    )
                }
            }
        };

        Ok(Self {
            expected_hash,
            verifiers,
        })
    }

    fn update(&mut self, data: &[u8]) {
        for verifier in &mut self.verifiers {
            verifier.update(data);
        }
    }

    fn finish(self, digest: &TDigest) -> anyhow::Result<()> {
        let mut tried = Vec::with_capacity(self.verifiers.len());
        for verifier in self.verifiers {
            let name = verifier.name();
            tried.push(name);
            if verifier.finalize_hex() == self.expected_hash {
                return Ok(());
            }
        }
        anyhow::bail!(
            "Downloaded blob hash mismatch for `{digest}` after validating with [{}]",
            tried.join(", ")
        );
    }
}

fn validate_downloaded_blob_size(digest: &TDigest, actual_size: usize) -> anyhow::Result<()> {
    let expected_size = usize::try_from(digest.size_in_bytes)
        .with_context(|| format!("Invalid negative digest size for `{digest}`"))?;
    anyhow::ensure!(
        actual_size == expected_size,
        "Downloaded blob size mismatch for `{digest}`: expected {expected_size} bytes, got {actual_size} bytes"
    );
    Ok(())
}

fn validate_downloaded_blob_hash(
    digest: &TDigest,
    data: &[u8],
    selected_digest_function: Option<digest_function::Value>,
) -> anyhow::Result<()> {
    let mut validators = BlobHashValidators::new(&digest.hash, selected_digest_function)?;
    validators.update(data);
    validators.finish(digest)
}

fn validate_downloaded_blob(
    digest: &TDigest,
    data: &[u8],
    selected_digest_function: Option<digest_function::Value>,
) -> anyhow::Result<()> {
    validate_downloaded_blob_size(digest, data.len())?;
    validate_downloaded_blob_hash(digest, data, selected_digest_function)
}

fn should_validate_upload_hash(digest: &TDigest) -> bool {
    matches!(digest.hash.len(), 40 | 64) && digest.hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_upload_blob(
    digest: &TDigest,
    data: &[u8],
    selected_digest_function: Option<digest_function::Value>,
) -> anyhow::Result<()> {
    validate_downloaded_blob_size(digest, data.len())?;
    if should_validate_upload_hash(digest) {
        validate_downloaded_blob_hash(digest, data, selected_digest_function)?;
    }
    Ok(())
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct RetryInfoDetail {
    #[prost(message, optional, tag = "1")]
    retry_delay: Option<::prost_types::Duration>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct PreconditionFailureDetail {
    #[prost(message, repeated, tag = "1")]
    violations: Vec<PreconditionFailureViolation>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct PreconditionFailureViolation {
    #[prost(string, tag = "1")]
    r#type: String,
    #[prost(string, tag = "2")]
    subject: String,
    #[prost(string, tag = "3")]
    description: String,
}

const RETRY_INFO_TYPE_URL: &str = "type.googleapis.com/google.rpc.RetryInfo";
const PRECONDITION_FAILURE_TYPE_URL: &str = "type.googleapis.com/google.rpc.PreconditionFailure";

fn check_status(status: Status) -> Result<(), REClientError> {
    if status.code == 0 {
        return Ok(());
    }

    Err(re_client_error_from_rpc_status(&status))
}

fn grpc_duration_to_duration(duration: &::prost_types::Duration) -> Option<Duration> {
    if duration.seconds < 0 || duration.nanos < 0 {
        return None;
    }

    Some(Duration::new(
        u64::try_from(duration.seconds).ok()?,
        u32::try_from(duration.nanos).ok()?,
    ))
}

fn retry_delay_from_rpc_status(status: &Status) -> Option<Duration> {
    status.details.iter().find_map(|detail| {
        if detail.type_url != RETRY_INFO_TYPE_URL {
            return None;
        }

        let retry_info = RetryInfoDetail::decode(detail.value.as_slice()).ok()?;
        retry_info
            .retry_delay
            .as_ref()
            .and_then(grpc_duration_to_duration)
    })
}

fn precondition_failures(status: &Status) -> impl Iterator<Item = PreconditionFailureDetail> + '_ {
    status.details.iter().filter_map(|detail| {
        if detail.type_url != PRECONDITION_FAILURE_TYPE_URL {
            return None;
        }

        PreconditionFailureDetail::decode(detail.value.as_slice()).ok()
    })
}

fn message_indicates_quota(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("quota") || message.contains("rate limit")
}

fn group_for_rpc_status(status: &Status) -> TCodeReasonGroup {
    if status.code == Code::ResourceExhausted as i32 && message_indicates_quota(&status.message) {
        TCodeReasonGroup::USER_QUOTA
    } else {
        TCodeReasonGroup::UNKNOWN
    }
}

fn format_rpc_status_message(status: &Status) -> String {
    let mut details = Vec::new();
    if let Some(retry_delay) = retry_delay_from_rpc_status(status) {
        details.push(format!(
            "RetryInfo(retry_delay_ms={})",
            retry_delay.as_millis()
        ));
    }

    for failure in precondition_failures(status) {
        for violation in failure.violations {
            details.push(format!(
                "PreconditionFailure(type={}, subject={}, description={})",
                violation.r#type, violation.subject, violation.description
            ));
        }
    }

    for detail in &status.details {
        if detail.type_url != RETRY_INFO_TYPE_URL
            && detail.type_url != PRECONDITION_FAILURE_TYPE_URL
        {
            details.push(format!("detail_type={}", detail.type_url));
        }
    }

    if details.is_empty() {
        status.message.clone()
    } else if status.message.is_empty() {
        details.join("; ")
    } else {
        format!("{} ({})", status.message, details.join("; "))
    }
}

fn re_client_error_from_rpc_status(status: &Status) -> REClientError {
    REClientError {
        code: TCode(status.code),
        message: format_rpc_status_message(status),
        group: group_for_rpc_status(status),
    }
}

fn tcode_is_retryable(code: TCode) -> bool {
    matches!(
        code,
        TCode::CANCELLED
            | TCode::UNKNOWN
            | TCode::DEADLINE_EXCEEDED
            | TCode::ABORTED
            | TCode::INTERNAL
            | TCode::UNAVAILABLE
            | TCode::RESOURCE_EXHAUSTED
    )
}

fn tcode_from_grpc_code(code: tonic::Code) -> TCode {
    match code {
        tonic::Code::Ok => TCode::OK,
        tonic::Code::Cancelled => TCode::CANCELLED,
        tonic::Code::Unknown => TCode::UNKNOWN,
        tonic::Code::InvalidArgument => TCode::INVALID_ARGUMENT,
        tonic::Code::DeadlineExceeded => TCode::DEADLINE_EXCEEDED,
        tonic::Code::NotFound => TCode::NOT_FOUND,
        tonic::Code::AlreadyExists => TCode::ALREADY_EXISTS,
        tonic::Code::PermissionDenied => TCode::PERMISSION_DENIED,
        tonic::Code::ResourceExhausted => TCode::RESOURCE_EXHAUSTED,
        tonic::Code::FailedPrecondition => TCode::FAILED_PRECONDITION,
        tonic::Code::Aborted => TCode::ABORTED,
        tonic::Code::OutOfRange => TCode::OUT_OF_RANGE,
        tonic::Code::Unimplemented => TCode::UNIMPLEMENTED,
        tonic::Code::Internal => TCode::INTERNAL,
        tonic::Code::Unavailable => TCode::UNAVAILABLE,
        tonic::Code::DataLoss => TCode::DATA_LOSS,
        tonic::Code::Unauthenticated => TCode::UNAUTHENTICATED,
    }
}

fn normalize_grpc_error(err: anyhow::Error) -> anyhow::Error {
    if err.downcast_ref::<REClientError>().is_some() {
        return err;
    }

    let re_client_error = err
        .downcast_ref::<tonic::Status>()
        .map(re_client_error_from_tonic_status)
        .or_else(|| {
            err.downcast_ref::<io::Error>()
                .and_then(tonic_status_from_io_error)
                .map(re_client_error_from_tonic_status)
        });
    match re_client_error {
        Some(re_client_error) => anyhow::Error::from(re_client_error),
        None => err,
    }
}

fn error_tcode(err: &anyhow::Error) -> Option<TCode> {
    err.downcast_ref::<REClientError>()
        .map(|status| status.code)
        .or_else(|| {
            err.downcast_ref::<tonic::Status>()
                .map(|status| tcode_from_grpc_code(status.code()))
        })
        .or_else(|| {
            err.downcast_ref::<io::Error>()
                .and_then(tonic_status_from_io_error)
                .map(|status| tcode_from_grpc_code(status.code()))
        })
}

fn grpc_error_retry_delay(err: &anyhow::Error) -> Option<Duration> {
    err.downcast_ref::<tonic::Status>()
        .and_then(tonic_status_rpc_status)
        .and_then(|status| retry_delay_from_rpc_status(&status))
        .or_else(|| {
            err.downcast_ref::<io::Error>()
                .and_then(tonic_status_from_io_error)
                .and_then(tonic_status_rpc_status)
                .and_then(|status| retry_delay_from_rpc_status(&status))
        })
}

fn is_transient_transport_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(io_error) = cause.downcast_ref::<io::Error>() {
            return is_transient_io_error(io_error);
        }
        // h2 does not expose its wrapped I/O error through source().
        cause
            .downcast_ref::<h2::Error>()
            .and_then(h2::Error::get_io)
            .is_some_and(is_transient_io_error)
    })
}

fn is_broken_connection_error(err: &anyhow::Error) -> bool {
    // The transport replaces a connection that a GOAWAY closed by itself.
    if is_refused_by_server(err) {
        return false;
    }
    if is_transient_transport_error(err) {
        return true;
    }

    if err
        .downcast_ref::<REClientError>()
        .is_some_and(|error| error.group == TCodeReasonGroup::RE_CONNECTION)
    {
        return true;
    }

    if err
        .downcast_ref::<tonic::Status>()
        .is_some_and(tonic_status_indicates_broken_connection)
    {
        return true;
    }

    if let Some(io_error) = err.downcast_ref::<io::Error>() {
        if tonic_status_from_io_error(io_error)
            .is_some_and(tonic_status_indicates_broken_connection)
        {
            return true;
        }
    }

    let message = format!("{err:#}").to_ascii_lowercase();
    message.contains("connection reset")
        || message.contains("connection refused")
        || message.contains("connection closed")
        || message.contains("broken pipe")
        || message.contains("transport error")
}

fn is_retryable_grpc_error(err: &anyhow::Error) -> bool {
    grpc_error_retry_delay(err).is_some()
        || error_tcode(err).is_some_and(tcode_is_retryable)
        || is_transient_transport_error(err)
}

fn jittered_retry_delay(base_delay: Duration) -> Duration {
    let random_bytes = Uuid::new_v4().into_bytes();
    let random = u16::from_be_bytes([random_bytes[0], random_bytes[1]]) as f64 / u16::MAX as f64;
    let jitter_ratio = GRPC_RETRY_JITTER * ((2.0 * random) - 1.0);
    Duration::try_from_secs_f64(base_delay.as_secs_f64() * (1.0 + jitter_ratio))
        .unwrap_or(base_delay)
}

async fn retry_grpc_request<T, Fut, F>(
    retries: usize,
    retry_max_delay: Duration,
    request: F,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
    F: FnMut() -> Fut,
{
    retry_grpc_request_with_reconnect(retries, retry_max_delay, request, || async {}).await
}

async fn retry_grpc_request_with_reconnect<T, Fut, F, RFut, R>(
    retries: usize,
    retry_max_delay: Duration,
    mut request: F,
    mut reconnect: R,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
    F: FnMut() -> Fut,
    RFut: Future<Output = ()>,
    R: FnMut() -> RFut,
{
    let mut retry_attempt = 0usize;
    let mut next_delay = Duration::from_millis(GRPC_RETRY_INITIAL_DELAY_MILLIS);

    loop {
        match request().await {
            Ok(response) => return Ok(response),
            Err(err) => {
                if retry_attempt >= retries || !is_retryable_grpc_error(&err) {
                    return Err(normalize_grpc_error(err));
                }

                if is_broken_connection_error(&err) {
                    reconnect().await;
                }

                let delay = grpc_error_retry_delay(&err)
                    .map(|delay| std::cmp::min(delay, retry_max_delay))
                    .unwrap_or_else(|| jittered_retry_delay(next_delay));
                tracing::debug!(
                    retry_attempt = retry_attempt + 1,
                    retries,
                    delay_ms = delay.as_millis(),
                    "Retrying transient gRPC failure"
                );
                tokio::time::sleep(delay).await;
                retry_attempt += 1;
                next_delay = std::cmp::min(next_delay.saturating_mul(2), retry_max_delay);
            }
        }
    }
}

async fn retry_grpc_request_with_client_reconnect<T, Fut, F>(
    grpc_clients: Arc<GRPCClients>,
    kind: GrpcClientKind,
    retries: usize,
    retry_max_delay: Duration,
    request: F,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
    F: FnMut() -> Fut,
{
    retry_grpc_request_with_reconnect(retries, retry_max_delay, request, || {
        let grpc_clients = grpc_clients.clone();
        async move {
            grpc_clients.reconnect_after_broken_connection(kind).await;
        }
    })
    .await
}

fn ttimestamp_to(ts: &TTimestamp) -> ::prost_types::Timestamp {
    ::prost_types::Timestamp {
        seconds: ts.seconds,
        nanos: ts.nanos,
    }
}

fn ttimestamp_from(ts: Option<::prost_types::Timestamp>) -> TTimestamp {
    match ts {
        Some(timestamp) => TTimestamp {
            seconds: timestamp.seconds,
            nanos: timestamp.nanos,
            ..Default::default()
        },
        None => TTimestamp::unix_epoch(),
    }
}

fn tany_to(any: &TAny) -> ::prost_types::Any {
    ::prost_types::Any {
        type_url: any.type_url.clone(),
        value: any.value.clone(),
    }
}

fn tany_from(any: ::prost_types::Any) -> TAny {
    TAny {
        type_url: any.type_url,
        value: any.value,
        ..Default::default()
    }
}

/// Contains information queried from the Remote Execution Capabilities service.
pub struct RECapabilities {
    /// Largest size of a message before being uploaded using bytestream service.
    /// 0 indicates no limit beyond constraint of underlying transport (which is unknown).
    max_total_batch_size: usize,
    /// Largest CAS blob the server accepts for uploads, if advertised.
    max_cas_blob_size_bytes: Option<i64>,
    /// Compressors supported by the "compressed-blobs" bytestream resources. Also used to decide
    /// whether we can request zstd-compressed `BatchReadBlobs` responses.
    supported_compressors: Vec<Compressor>,
    /// Compressors supported for BatchUpdateBlobs inlined data.
    supported_batch_update_compressors: Vec<Compressor>,
    /// Supported nonzero execution priority ranges.
    execution_priority_ranges: Vec<PriorityRange>,
    /// Whether the action cache accepts updates, if advertised by the server.
    action_cache_update_enabled: Option<bool>,
    /// Whether remote execution is enabled, if advertised by the server.
    execution_enabled: Option<bool>,
    /// Whether the server supports CAS SplitBlob.
    blob_split_supported: bool,
    /// Whether the server supports CAS SpliceBlob.
    blob_splice_supported: bool,
    /// FastCDC 2020 chunking parameters advertised by the remote cache.
    fast_cdc_2020: Option<FastCdc2020Config>,
}

/// Contains runtime options for the remote execution client as set under `buck2_re_client`
pub struct RERuntimeOpts {
    /// Use the Meta version of the request metadata
    use_fbcode_metadata: bool,
    /// Maximum number of concurrent upload requests.
    max_concurrent_uploads_per_action: Option<usize>,
    /// Time that digests are assumed to live in CAS after being touched.
    cas_ttl_secs: i64,
    /// Maximum number of digests per `FindMissingBlobs` RPC.
    find_missing_blobs_batch_size: usize,
    /// Whether to request zstd-compressed `BatchReadBlobs` responses (server supports zstd).
    batch_read_zstd: bool,
    /// Whether to chunk large remote-cache blobs using FastCDC 2020 and SpliceBlob.
    remote_cache_chunking: bool,
    /// Minimum blob size for remote cache compression.
    remote_cache_compression_threshold: usize,
    /// Number of retries to apply for transient gRPC errors.
    retries: usize,
    /// Maximum delay between retry attempts.
    retry_max_delay_ms: u64,
    /// Per-attempt timeout for unary gRPC requests.
    grpc_request_timeout: Duration,
    /// Maximum idle time for a ByteStream download before the stream is retried.
    bytestream_progress_timeout: Duration,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Compressor {
    Zstd,
    Deflate,
    Brotli,
}

impl Compressor {
    fn from_grpc(val: i32) -> Option<Self> {
        if val == compressor::Value::Zstd as i32 {
            Some(Self::Zstd)
        } else if val == compressor::Value::Deflate as i32 {
            Some(Self::Deflate)
        } else if val == compressor::Value::Brotli as i32 {
            Some(Self::Brotli)
        } else {
            None
        }
    }

    fn as_grpc(self) -> i32 {
        match self {
            Self::Zstd => compressor::Value::Zstd as i32,
            Self::Deflate => compressor::Value::Deflate as i32,
            Self::Brotli => compressor::Value::Brotli as i32,
        }
    }

    /// The compressor name used in compressed-blob resource paths
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Zstd => "zstd",
            Self::Deflate => "deflate",
            Self::Brotli => "brotli",
        }
    }
}

/// Decompress a zstd-compressed blob returned in a `BatchReadBlobs` response.
async fn zstd_decompress_blob(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut decoder = ZstdDecoder::new(Cursor::new(data));
    decoder.multiple_members(true);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).await?;
    Ok(out)
}

fn compressor_names(compressors: &[Compressor]) -> String {
    if compressors.is_empty() {
        return "<none>".to_owned();
    }

    compressors
        .iter()
        .map(Compressor::name)
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PriorityRange {
    min_priority: i32,
    max_priority: i32,
}

fn priority_ranges(capabilities: &PriorityCapabilities) -> Vec<PriorityRange> {
    capabilities
        .priorities
        .iter()
        .map(|range| PriorityRange {
            min_priority: range.min_priority,
            max_priority: range.max_priority,
        })
        .collect()
}

fn priority_range_names(ranges: &[PriorityRange]) -> String {
    if ranges.is_empty() {
        return "<unknown>".to_owned();
    }

    ranges
        .iter()
        .map(|range| format!("{}-{}", range.min_priority, range.max_priority))
        .collect::<Vec<_>>()
        .join(",")
}

fn action_cache_update_enabled_from_capabilities(
    cache_capabilities: Option<&CacheCapabilities>,
) -> bool {
    cache_capabilities
        .and_then(|cache_cap| cache_cap.action_cache_update_capabilities.as_ref())
        .is_some_and(|capabilities| capabilities.update_enabled)
}

fn execution_enabled_from_capabilities(
    execution_capabilities: Option<&ExecutionCapabilities>,
) -> bool {
    execution_capabilities.is_some_and(|capabilities| capabilities.exec_enabled)
}

fn select_preferred_compressor(compressors: &[Compressor]) -> Option<Compressor> {
    if compressors.contains(&Compressor::Zstd) {
        Some(Compressor::Zstd)
    } else if compressors.contains(&Compressor::Brotli) {
        Some(Compressor::Brotli)
    } else if compressors.contains(&Compressor::Deflate) {
        Some(Compressor::Deflate)
    } else {
        None
    }
}

fn compression_for_blob(
    compressor: Option<Compressor>,
    size_in_bytes: i64,
    threshold: usize,
) -> Option<Compressor> {
    let size = usize::try_from(size_in_bytes).ok()?;
    if size == 0 || size < threshold {
        None
    } else {
        compressor
    }
}

async fn compress_data(data: Vec<u8>, compressor: Compressor) -> anyhow::Result<Vec<u8>> {
    async fn read_all(mut reader: impl AsyncRead + Unpin) -> anyhow::Result<Vec<u8>> {
        let mut data = Vec::new();
        reader.read_to_end(&mut data).await?;
        Ok(data)
    }

    match compressor {
        Compressor::Zstd => read_all(ZstdEncoder::new(Cursor::new(data))).await,
        Compressor::Deflate => read_all(DeflateEncoder::new(Cursor::new(data))).await,
        Compressor::Brotli => read_all(BrotliEncoder::new(Cursor::new(data))).await,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FastCdc2020Config {
    avg_chunk_size_bytes: u64,
    seed: u32,
}

#[derive(Debug)]
struct LocalChunkCache {
    root: PathBuf,
}

impl LocalChunkCache {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn path_for(&self, digest: &TDigest) -> Option<PathBuf> {
        if digest.size_in_bytes < 0 || digest.hash.is_empty() {
            return None;
        }
        if !digest.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }

        let hash = digest.hash.to_ascii_lowercase();
        let prefix_len = hash.len().min(2);
        let prefix = &hash[..prefix_len];
        Some(
            self.root
                .join(hash.len().to_string())
                .join(prefix)
                .join(format!("{}-{}", hash, digest.size_in_bytes)),
        )
    }

    async fn read(
        &self,
        digest: &TDigest,
        selected_digest_function: Option<digest_function::Value>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(path) = self.path_for(digest) else {
            return Ok(None);
        };

        match tokio::fs::read(&path).await {
            Ok(blob) => match validate_downloaded_blob(digest, &blob, selected_digest_function) {
                Ok(()) => Ok(Some(blob)),
                Err(error) => {
                    tracing::debug!(
                        path = %path.display(),
                        digest = %digest,
                        %error,
                        "Ignoring corrupt local FastCDC chunk cache entry"
                    );
                    let _unused = tokio::fs::remove_file(&path).await;
                    Ok(None)
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                tracing::debug!(
                    path = %path.display(),
                    digest = %digest,
                    %error,
                    "Failed to read local FastCDC chunk cache entry"
                );
                Ok(None)
            }
        }
    }

    async fn write(
        &self,
        digest: &TDigest,
        blob: &[u8],
        selected_digest_function: Option<digest_function::Value>,
    ) {
        let Some(path) = self.path_for(digest) else {
            return;
        };
        if let Err(error) = validate_downloaded_blob(digest, blob, selected_digest_function) {
            tracing::debug!(
                path = %path.display(),
                digest = %digest,
                %error,
                "Skipping invalid local FastCDC chunk cache write"
            );
            return;
        }

        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(error) = tokio::fs::create_dir_all(parent).await {
            tracing::debug!(
                path = %parent.display(),
                digest = %digest,
                %error,
                "Failed to create local FastCDC chunk cache directory"
            );
            return;
        }

        let tmp_path = parent.join(format!(".{}.tmp", Uuid::new_v4()));
        if let Err(error) = tokio::fs::write(&tmp_path, blob).await {
            tracing::debug!(
                path = %tmp_path.display(),
                digest = %digest,
                %error,
                "Failed to write local FastCDC chunk cache entry"
            );
            let _unused = tokio::fs::remove_file(&tmp_path).await;
            return;
        }

        if let Err(error) = tokio::fs::rename(&tmp_path, &path).await {
            tracing::debug!(
                path = %path.display(),
                digest = %digest,
                %error,
                "Failed to commit local FastCDC chunk cache entry"
            );
            let _unused = tokio::fs::remove_file(&tmp_path).await;
        }
    }
}

impl FastCdc2020Config {
    fn min_chunk_size_bytes(&self) -> u64 {
        self.avg_chunk_size_bytes / 4
    }

    fn max_chunk_size_bytes(&self) -> u64 {
        self.avg_chunk_size_bytes * 4
    }

    fn chunking_threshold_bytes(&self) -> u64 {
        self.max_chunk_size_bytes()
    }

    fn chunking_function(&self) -> TChunkingFunction {
        TChunkingFunction::FastCdc2020
    }

    fn normalization_level(&self) -> fastcdc::v2020::Normalization {
        fastcdc::v2020::Normalization::Level2
    }
}

fn fast_cdc_2020_config_from_capabilities(
    cache_capabilities: Option<&CacheCapabilities>,
) -> Option<FastCdc2020Config> {
    let params = cache_capabilities?.fast_cdc_2020_params.as_ref()?;
    let configured_avg = params.avg_chunk_size_bytes;
    let avg_chunk_size_bytes =
        if (1024..=1024 * 1024).contains(&configured_avg) && configured_avg.is_power_of_two() {
            configured_avg
        } else {
            DEFAULT_FAST_CDC_2020_AVG_CHUNK_SIZE
        };

    Some(FastCdc2020Config {
        avg_chunk_size_bytes,
        seed: params.seed,
    })
}

fn preferred_split_blob_chunking_function(
    capabilities: &RECapabilities,
    requested: TChunkingFunction,
) -> TChunkingFunction {
    if requested != TChunkingFunction::Unknown {
        return requested;
    }

    capabilities.fast_cdc_2020.as_ref().map_or(
        TChunkingFunction::Unknown,
        FastCdc2020Config::chunking_function,
    )
}

fn validate_chunking_function_supported(
    capabilities: &RECapabilities,
    chunking_function: TChunkingFunction,
) -> anyhow::Result<()> {
    match chunking_function {
        TChunkingFunction::Unknown => Ok(()),
        TChunkingFunction::FastCdc2020 if capabilities.fast_cdc_2020.is_some() => Ok(()),
        TChunkingFunction::FastCdc2020 => Err(anyhow::anyhow!(
            "FastCDC 2020 chunking is not supported by the remote server"
        )),
        TChunkingFunction::RepMaxCdc => Err(anyhow::anyhow!(
            "RepMaxCDC chunking is not supported by this client"
        )),
    }
}

fn validate_remote_cache_chunking_enabled(
    remote_cache_chunking: bool,
    capabilities: &RECapabilities,
) -> anyhow::Result<()> {
    if !remote_cache_chunking {
        return Ok(());
    }

    validate_blob_split_supported(capabilities.blob_split_supported)?;
    validate_blob_splice_supported(capabilities.blob_splice_supported)?;
    anyhow::ensure!(
        capabilities.fast_cdc_2020.is_some(),
        "`remote_cache_chunking` requires FastCDC 2020 parameters from the remote server"
    );

    Ok(())
}

fn digest_blob(data: &[u8], digest_function: digest_function::Value) -> anyhow::Result<TDigest> {
    let hash = match digest_function {
        digest_function::Value::Sha1 => hex::encode(Sha1::digest(data)),
        digest_function::Value::Sha256 => hex::encode(Sha256::digest(data)),
        digest_function::Value::Blake3 => blake3::hash(data).to_hex().to_string(),
        _ => {
            anyhow::bail!(
                "Digest function {digest_function:?} is not supported for FastCDC chunk digests"
            )
        }
    };

    Ok(TDigest {
        hash,
        size_in_bytes: i64::try_from(data.len()).context("Blob is too large to digest")?,
        ..Default::default()
    })
}

fn chunk_inlined_blob_fast_cdc_2020(
    blob: &InlinedBlobWithDigest,
    config: &FastCdc2020Config,
    digest_function: digest_function::Value,
) -> anyhow::Result<Vec<InlinedBlobWithDigest>> {
    let min_size = usize::try_from(config.min_chunk_size_bytes())
        .context("FastCDC minimum chunk size does not fit usize")?;
    let avg_size = usize::try_from(config.avg_chunk_size_bytes)
        .context("FastCDC average chunk size does not fit usize")?;
    let max_size = usize::try_from(config.max_chunk_size_bytes())
        .context("FastCDC maximum chunk size does not fit usize")?;

    let chunker = fastcdc::v2020::FastCDC::with_level_and_seed(
        &blob.blob,
        min_size,
        avg_size,
        max_size,
        config.normalization_level(),
        u64::from(config.seed),
    );

    let mut chunks = Vec::new();
    for chunk in chunker {
        let end = chunk
            .offset
            .checked_add(chunk.length)
            .context("FastCDC chunk range overflowed")?;
        let data = blob
            .blob
            .get(chunk.offset..end)
            .context("FastCDC chunk range was outside the blob")?
            .to_vec();
        chunks.push(InlinedBlobWithDigest {
            digest: digest_blob(&data, digest_function)?,
            blob: data,
            ..Default::default()
        });
    }

    Ok(chunks)
}

fn chunk_file_fast_cdc_2020(
    path: &str,
    config: &FastCdc2020Config,
    digest_function: digest_function::Value,
) -> anyhow::Result<Vec<InlinedBlobWithDigest>> {
    let min_size = usize::try_from(config.min_chunk_size_bytes())
        .context("FastCDC minimum chunk size does not fit usize")?;
    let avg_size = usize::try_from(config.avg_chunk_size_bytes)
        .context("FastCDC average chunk size does not fit usize")?;
    let max_size = usize::try_from(config.max_chunk_size_bytes())
        .context("FastCDC maximum chunk size does not fit usize")?;
    let file = std::fs::File::open(path).with_context(|| format!("Opening `{path}` failed"))?;
    let chunker = fastcdc::v2020::StreamCDC::with_level_and_seed(
        file,
        min_size,
        avg_size,
        max_size,
        config.normalization_level(),
        u64::from(config.seed),
    );

    let mut chunks = Vec::new();
    for chunk in chunker {
        let chunk = chunk.with_context(|| format!("Reading FastCDC chunk from `{path}` failed"))?;
        chunks.push(InlinedBlobWithDigest {
            digest: digest_blob(&chunk.data, digest_function)?,
            blob: chunk.data,
            ..Default::default()
        });
    }

    Ok(chunks)
}

fn chunking_function_to_grpc(chunking_function: TChunkingFunction) -> i32 {
    (match chunking_function {
        TChunkingFunction::Unknown => chunking_function::Value::Unknown,
        TChunkingFunction::FastCdc2020 => chunking_function::Value::FastCdc2020,
        TChunkingFunction::RepMaxCdc => chunking_function::Value::RepMaxCdc,
    }) as i32
}

fn chunking_function_from_grpc(chunking_function: i32) -> TChunkingFunction {
    match chunking_function::Value::try_from(chunking_function).ok() {
        Some(chunking_function::Value::FastCdc2020) => TChunkingFunction::FastCdc2020,
        Some(chunking_function::Value::RepMaxCdc) => TChunkingFunction::RepMaxCdc,
        Some(chunking_function::Value::Unknown) | None => TChunkingFunction::Unknown,
    }
}

fn validate_blob_split_supported(blob_split_supported: bool) -> anyhow::Result<()> {
    if blob_split_supported {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "CAS SplitBlob is not supported by the remote server"
        ))
    }
}

fn validate_blob_splice_supported(blob_splice_supported: bool) -> anyhow::Result<()> {
    if blob_splice_supported {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "CAS SpliceBlob is not supported by the remote server"
        ))
    }
}

fn validate_splice_blob_response_digest(
    requested_digest: &Digest,
    response: GSpliceBlobResponse,
) -> anyhow::Result<TDigest> {
    let Some(response_digest) = response.blob_digest else {
        return Err(anyhow::anyhow!("SpliceBlob response omitted blob digest"));
    };

    if &response_digest != requested_digest {
        return Err(anyhow::anyhow!(
            "SpliceBlob response included unexpected digest `{}`; requested `{}`",
            digest_name(&response_digest),
            digest_name(requested_digest),
        ));
    }

    Ok(tdigest_from(response_digest))
}

fn validate_split_blob_response(
    requested_digest: &Digest,
    response: GSplitBlobResponse,
) -> anyhow::Result<Vec<TDigest>> {
    validate_chunk_digests_reconstruct_blob(
        "SplitBlob response",
        requested_digest,
        &response.chunk_digests,
    )?;

    Ok(response
        .chunk_digests
        .into_iter()
        .map(tdigest_from)
        .collect::<Vec<_>>())
}

fn validate_chunk_digests_reconstruct_blob(
    context: &str,
    requested_digest: &Digest,
    chunk_digests: &[Digest],
) -> anyhow::Result<()> {
    if requested_digest.size_bytes > 0 && chunk_digests.is_empty() {
        return Err(anyhow::anyhow!(
            "{context} included no chunks for non-empty digest `{}`",
            digest_name(requested_digest),
        ));
    }

    let mut total_size = 0i64;
    for chunk_digest in chunk_digests {
        if chunk_digest.hash.len() != requested_digest.hash.len() {
            return Err(anyhow::anyhow!(
                "{context} included chunk digest `{}` with hash length {}, expected {}",
                digest_name(chunk_digest),
                chunk_digest.hash.len(),
                requested_digest.hash.len(),
            ));
        }
        if chunk_digest.size_bytes < 0 {
            return Err(anyhow::anyhow!(
                "{context} included negative-size chunk digest `{}`",
                digest_name(chunk_digest),
            ));
        }
        total_size = total_size
            .checked_add(chunk_digest.size_bytes)
            .with_context(|| {
                format!(
                    "{context} chunks are too large to sum for requested digest `{}`",
                    digest_name(requested_digest),
                )
            })?;
    }

    if total_size != requested_digest.size_bytes {
        return Err(anyhow::anyhow!(
            "{context} chunks sum to {total_size} bytes; requested digest `{}` has {} bytes",
            digest_name(requested_digest),
            requested_digest.size_bytes,
        ));
    }

    Ok(())
}

pub struct REClientBuilder;

impl REClientBuilder {
    /// `digest_functions` are the functions that the digests the client is given were
    /// computed with.
    pub async fn build_and_connect(
        opts: &Buck2OssReConfiguration,
        digest_functions: DigestFunctions,
    ) -> anyhow::Result<REClient> {
        Self::connect(opts, digest_functions, CACHE_CAPABILITIES_TIMEOUT).await
    }

    /// As [`Self::build_and_connect`]. A cache that is not the engine has
    /// `cache_capabilities_timeout` to say which digest functions it has.
    pub(crate) async fn connect(
        opts: &Buck2OssReConfiguration,
        digest_functions: DigestFunctions,
        cache_capabilities_timeout: Duration,
    ) -> anyhow::Result<REClient> {
        // Create channel config once (reads TLS files)
        let channel_config = ChannelConfig::new(opts)
            .await
            .context("Failed to create channel config")?;

        let engine_address = opts.engine_address.as_ref().context("No engine address")?;
        let interceptor = InjectHeadersInterceptor::new(&opts.http_headers)?;
        let names = BlobNames::new(opts.instance_name.clone(), digest_functions);
        let retries = opts.retries.unwrap_or(DEFAULT_RETRIES);
        let retry_max_delay_ms = opts
            .retry_max_delay_ms
            .unwrap_or(DEFAULT_RETRY_MAX_DELAY_MILLIS);
        let grpc_request_timeout = Duration::from_secs(
            opts.grpc_request_timeout_secs
                .unwrap_or(DEFAULT_GRPC_REQUEST_TIMEOUT_SECS),
        );
        let bytestream_progress_timeout = Duration::from_secs(
            opts.bytestream_progress_timeout_secs
                .unwrap_or(DEFAULT_BYTESTREAM_PROGRESS_TIMEOUT_SECS),
        );

        let (capabilities, servers) = if opts.capabilities.unwrap_or(true) {
            // Channels for fetching capabilities are created here. Other channels are created
            // on-demand through the connection pool.
            let server = ServerOfCapabilities {
                channel_config: &channel_config,
                interceptor: &interceptor,
                names: &names,
                max_decoding_message_size: opts.max_decoding_message_size,
                retries,
                retry_max_delay: Duration::from_millis(retry_max_delay_ms),
                grpc_request_timeout,
            };
            let capabilities = server.get_capabilities(engine_address).await?;
            let servers = server
                .digest_functions(
                    opts,
                    engine_address,
                    &capabilities,
                    cache_capabilities_timeout,
                )
                .await;
            let capabilities = Self::parse_capabilities(capabilities, opts.max_total_batch_size);
            (capabilities, servers)
        } else {
            let capabilities = RECapabilities {
                max_total_batch_size: DEFAULT_MAX_TOTAL_BATCH_SIZE,
                max_cas_blob_size_bytes: None,
                supported_compressors: Vec::new(),
                supported_batch_update_compressors: Vec::new(),
                execution_priority_ranges: Vec::new(),
                action_cache_update_enabled: None,
                execution_enabled: None,
                blob_split_supported: false,
                blob_splice_supported: false,
                fast_cdc_2020: None,
            };
            (capabilities, Servers::default())
        };
        let names = names.with_servers(servers);
        validate_remote_cache_chunking_enabled(opts.remote_cache_chunking, &capabilities)?;
        let local_chunk_cache = opts
            .remote_cache_chunk_cache_dir
            .as_deref()
            .map(|path| {
                let path =
                    substitute_env_vars(path).context("Invalid `remote_cache_chunk_cache_dir`")?;
                anyhow::ensure!(
                    !path.is_empty(),
                    "`remote_cache_chunk_cache_dir` must not be empty"
                );
                Ok(LocalChunkCache::new(PathBuf::from(path)))
            })
            .transpose()?;

        let max_decoding_msg_size = opts
            .max_decoding_message_size
            .unwrap_or(capabilities.max_total_batch_size * 2);

        if max_decoding_msg_size < capabilities.max_total_batch_size {
            return Err(anyhow::anyhow!(
                "Attribute `max_decoding_message_size` must always be equal or higher to `max_total_batch_size`"
            ));
        }

        // Choose compressors for ByteStream and inlined batch uploads.
        let bystream_compressor = select_preferred_compressor(&capabilities.supported_compressors);
        let batch_update_compressor =
            select_preferred_compressor(&capabilities.supported_batch_update_compressors);
        let remote_cache_compression_threshold = opts
            .remote_cache_compression_threshold
            .unwrap_or(DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD);

        tracing::info!(
            max_total_batch_size = capabilities.max_total_batch_size,
            max_cas_blob_size_bytes = ?capabilities.max_cas_blob_size_bytes,
            execution_priority_ranges = %priority_range_names(&capabilities.execution_priority_ranges),
            supported_compressors = %compressor_names(&capabilities.supported_compressors),
            selected_bystream_compressor = %bystream_compressor
                .as_ref()
                .map_or("<none>", Compressor::name),
            action_cache_update_enabled = ?capabilities.action_cache_update_enabled,
            execution_enabled = ?capabilities.execution_enabled,
            blob_split_supported = capabilities.blob_split_supported,
            blob_splice_supported = capabilities.blob_splice_supported,
            fast_cdc_2020_avg_chunk_size_bytes = ?capabilities.fast_cdc_2020
                .as_ref()
                .map(|config| config.avg_chunk_size_bytes),
            fast_cdc_2020_seed = ?capabilities.fast_cdc_2020
                .as_ref()
                .map(|config| config.seed),
            local_fast_cdc_chunk_cache_dir = ?local_chunk_cache
                .as_ref()
                .map(|cache| cache.root.display().to_string()),
            "RE server capabilities"
        );

        // Extract addresses
        let cas_address = opts.cas_address.clone().context("No CAS address")?;
        let action_cache_address = opts
            .action_cache_address
            .clone()
            .context("No action cache address")?;

        // Create connection pool
        let min_connections = opts.min_connections.unwrap_or(1).max(1);
        let max_connections = opts.max_connections.unwrap_or(100).max(min_connections);
        let pool_config = PoolConfig {
            min_connections,
            max_connections,
            max_concurrency_per_connection: opts.max_concurrency_per_connection.unwrap_or(100),
        };
        let pool = ChannelPool::new(pool_config, channel_config);

        let grpc_clients = GRPCClients {
            pool: Arc::new(pool),
            cas_address,
            engine_address: engine_address.clone(),
            action_cache_address,
            interceptor,
            max_decoding_message_size: max_decoding_msg_size,
        };

        Ok(REClient::new(
            RERuntimeOpts {
                use_fbcode_metadata: opts.use_fbcode_metadata,
                max_concurrent_uploads_per_action: opts.max_concurrent_uploads_per_action,
                // NOTE: This is an arbitrary number because RBE does not return information
                // on the TTL of the remote blob.
                cas_ttl_secs: opts.cas_ttl_secs.unwrap_or(3 * 60 * 60),
                find_missing_blobs_batch_size: opts
                    .find_missing_blobs_batch_size
                    .unwrap_or(100)
                    .max(1),
                batch_read_zstd: capabilities
                    .supported_compressors
                    .contains(&Compressor::Zstd),
                remote_cache_chunking: opts.remote_cache_chunking,
                remote_cache_compression_threshold,
                retries,
                retry_max_delay_ms,
                grpc_request_timeout,
                bytestream_progress_timeout,
            },
            grpc_clients,
            capabilities,
            names,
            bystream_compressor,
            batch_update_compressor,
            local_chunk_cache,
        ))
    }

    fn parse_capabilities(
        resp: ServerCapabilities,
        max_total_batch_size: Option<usize>,
    ) -> RECapabilities {
        // TODO use more of the capabilities of the remote build executor

        let supported_compressors = if let Some(cache_cap) = &resp.cache_capabilities {
            cache_cap
                .supported_compressors
                .iter()
                .copied()
                .filter_map(Compressor::from_grpc)
                .collect()
        } else {
            Vec::new()
        };
        let supported_batch_update_compressors = if let Some(cache_cap) = &resp.cache_capabilities {
            cache_cap
                .supported_batch_update_compressors
                .iter()
                .copied()
                .filter_map(Compressor::from_grpc)
                .collect()
        } else {
            Vec::new()
        };

        let max_total_batch_size_from_capabilities: Option<usize> =
            resp.cache_capabilities.as_ref().and_then(|cache_cap| {
                let size = cache_cap.max_batch_total_size_bytes as usize;
                // A value of 0 means no limit is set
                if size != 0 { Some(size) } else { None }
            });

        let max_total_batch_size =
            match (max_total_batch_size_from_capabilities, max_total_batch_size) {
                (Some(cap), Some(config)) => std::cmp::min(cap, config),
                (Some(cap), None) => cap,
                (None, Some(config)) => config,
                (None, None) => DEFAULT_MAX_TOTAL_BATCH_SIZE,
            };

        RECapabilities {
            max_total_batch_size,
            supported_batch_update_compressors,
            max_cas_blob_size_bytes: resp.cache_capabilities.as_ref().and_then(|cache_cap| {
                let size = cache_cap.max_cas_blob_size_bytes;
                if size > 0 { Some(size) } else { None }
            }),
            supported_compressors,
            execution_priority_ranges: resp
                .execution_capabilities
                .as_ref()
                .and_then(|exec_cap| exec_cap.execution_priority_capabilities.as_ref())
                .map(priority_ranges)
                .unwrap_or_default(),
            action_cache_update_enabled: Some(action_cache_update_enabled_from_capabilities(
                resp.cache_capabilities.as_ref(),
            )),
            execution_enabled: Some(execution_enabled_from_capabilities(
                resp.execution_capabilities.as_ref(),
            )),
            blob_split_supported: resp
                .cache_capabilities
                .as_ref()
                .is_some_and(|cache_cap| cache_cap.split_blob_support),
            blob_splice_supported: resp
                .cache_capabilities
                .as_ref()
                .is_some_and(|cache_cap| cache_cap.splice_blob_support),
            fast_cdc_2020: fast_cdc_2020_config_from_capabilities(resp.cache_capabilities.as_ref()),
        }
    }
}

/// What it takes to ask a server for its capabilities.
struct ServerOfCapabilities<'a> {
    channel_config: &'a ChannelConfig,
    interceptor: &'a InjectHeadersInterceptor,
    names: &'a BlobNames,
    max_decoding_message_size: Option<usize>,
    retries: usize,
    retry_max_delay: Duration,
    grpc_request_timeout: Duration,
}

impl ServerOfCapabilities<'_> {
    /// The capabilities of the server at `address`.
    async fn get_capabilities(&self, address: &str) -> anyhow::Result<ServerCapabilities> {
        let channel = create_channel(self.channel_config, address)
            .context("Error creating Capabilities channel")?;
        let mut client = CapabilitiesClient::with_interceptor(channel, self.interceptor.dupe());
        if let Some(max_decoding_message_size) = self.max_decoding_message_size {
            client = client.max_decoding_message_size(max_decoding_message_size);
        }

        retry_grpc_request(self.retries, self.retry_max_delay, || {
            let mut client = client.clone();
            let mut request = tonic::Request::new(self.names.get_capabilities());
            request.set_timeout(self.grpc_request_timeout);
            async move { Ok(client.get_capabilities(request).await?.into_inner()) }
        })
        .await
        .context("Failed to query capabilities of remote")
    }

    /// What the servers of the build say of the digest functions that they have: the engine,
    /// whose capabilities `engine` are, for the actions that it executes, and the CAS and the
    /// action cache. A cache that is not the engine is asked for its own capabilities, and has
    /// `timeout` to give them. One that does not is not known to lack any function.
    async fn digest_functions(
        &self,
        opts: &Buck2OssReConfiguration,
        engine_address: &str,
        engine: &ServerCapabilities,
        timeout: Duration,
    ) -> Servers {
        let cache = async |address: &Option<String>| {
            let Some(address) = address else {
                return ServerFunctions::default();
            };
            if address == engine_address {
                return ServerFunctions::of_cache(address, engine);
            }
            match tokio::time::timeout(timeout, self.get_capabilities(address)).await {
                Ok(Ok(capabilities)) => ServerFunctions::of_cache(address, &capabilities),
                Ok(Err(e)) => {
                    tracing::debug!("No capabilities from the cache at {address}: {e:#}");
                    ServerFunctions::default()
                }
                Err(_) => {
                    tracing::debug!("No capabilities from the cache at {address} in {timeout:?}");
                    ServerFunctions::default()
                }
            }
        };
        let (cas, action_cache) = (&opts.cas_address, &opts.action_cache_address);
        let other_action_cache = async {
            if action_cache == cas {
                None
            } else {
                Some(cache(action_cache).await)
            }
        };
        let (cas, action_cache) = futures::future::join(cache(cas), other_action_cache).await;
        Servers {
            action_cache: action_cache.unwrap_or_else(|| cas.clone()),
            cas,
            execution: ServerFunctions::of_execution(engine_address, engine),
        }
    }
}

#[derive(Clone, Dupe)]
struct InjectHeadersInterceptor {
    headers: Arc<Vec<(MetadataKey<metadata::Ascii>, MetadataValue<metadata::Ascii>)>>,
}

impl InjectHeadersInterceptor {
    pub fn new(headers: &[HttpHeader]) -> anyhow::Result<Self> {
        let headers = headers
            .iter()
            .map(|h| {
                // This means we can't have `$` in a header key or value, which isn't great. On the
                // flip side, env vars are good for things like credentials, which those headers
                // are likely to contain. In time, we should allow escaping.
                let key = substitute_env_vars(&h.key)?;
                let value = substitute_env_vars(&h.value)?;

                let key = MetadataKey::<metadata::Ascii>::from_bytes(key.as_bytes())
                    .with_context(|| format!("Invalid key in header: `{key}: {value}`"))?;

                let value = MetadataValue::try_from(&value)
                    .with_context(|| format!("Invalid value in header: `{key}: {value}`"))?;

                anyhow::Ok((key, value))
            })
            .collect::<Result<_, _>>()
            .context("Error converting headers")?;

        Ok(Self {
            headers: Arc::new(headers),
        })
    }
}

impl Interceptor for InjectHeadersInterceptor {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        for (k, v) in self.headers.iter() {
            request.metadata_mut().insert(k.clone(), v.clone());
        }
        Ok(request)
    }
}

type GrpcService = InterceptedService<PooledChannel, InjectHeadersInterceptor>;

fn build_cas_client(
    channel: PooledChannel,
    interceptor: InjectHeadersInterceptor,
    max_decoding_message_size: usize,
) -> ContentAddressableStorageClient<GrpcService> {
    ContentAddressableStorageClient::with_interceptor(channel, interceptor)
        .max_decoding_message_size(max_decoding_message_size)
}

fn build_action_cache_client(
    channel: PooledChannel,
    interceptor: InjectHeadersInterceptor,
    max_decoding_message_size: usize,
) -> ActionCacheClient<GrpcService> {
    ActionCacheClient::with_interceptor(channel, interceptor)
        .max_decoding_message_size(max_decoding_message_size)
}

fn build_bytestream_client(
    channel: PooledChannel,
    interceptor: InjectHeadersInterceptor,
    max_decoding_message_size: usize,
) -> ByteStreamClient<GrpcService> {
    ByteStreamClient::with_interceptor(channel, interceptor)
        .max_decoding_message_size(max_decoding_message_size)
}

#[derive(Debug, Copy, Clone)]
enum GrpcClientKind {
    Cas,
    ActionCache,
    ByteStream,
}

pub struct GRPCClients {
    pool: Arc<ChannelPool>,
    cas_address: String,
    engine_address: String,
    action_cache_address: String,
    interceptor: InjectHeadersInterceptor,
    max_decoding_message_size: usize,
}

impl GRPCClients {
    fn address(&self, kind: GrpcClientKind) -> &str {
        match kind {
            GrpcClientKind::Cas | GrpcClientKind::ByteStream => &self.cas_address,
            GrpcClientKind::ActionCache => &self.action_cache_address,
        }
    }

    async fn channel(&self, kind: GrpcClientKind) -> anyhow::Result<PooledChannel> {
        self.pool.get(self.address(kind)).await
    }

    async fn cas_client(&self) -> anyhow::Result<ContentAddressableStorageClient<GrpcService>> {
        Ok(build_cas_client(
            self.channel(GrpcClientKind::Cas).await?,
            self.interceptor.dupe(),
            self.max_decoding_message_size,
        ))
    }

    async fn action_cache_client(&self) -> anyhow::Result<ActionCacheClient<GrpcService>> {
        Ok(build_action_cache_client(
            self.channel(GrpcClientKind::ActionCache).await?,
            self.interceptor.dupe(),
            self.max_decoding_message_size,
        ))
    }

    async fn bytestream_client(&self) -> anyhow::Result<ByteStreamClient<GrpcService>> {
        Ok(build_bytestream_client(
            self.channel(GrpcClientKind::ByteStream).await?,
            self.interceptor.dupe(),
            self.max_decoding_message_size,
        ))
    }

    /// Replaces the pool's connections to the address `kind` uses. Calls
    /// already running keep theirs.
    async fn reconnect_after_broken_connection(&self, kind: GrpcClientKind) {
        self.pool.reset(self.address(kind)).await;
        tracing::debug!(?kind, "Reconnected gRPC client after transport failure");
    }
}

#[derive(Debug, Copy, Clone)]
enum DigestRemoteState {
    ExistsOnRemote,
    Missing,
}

struct FindMissingCache {
    cache: LruCache<TDigest, DigestRemoteState>,
    /// To avoid a situation where we cache that an artifact is available remotely, but the artifact then expires
    /// we clear our local cache once every `ttl`.
    ttl: Duration,
    last_check: Instant,
}

impl FindMissingCache {
    fn clear_if_ttl_expires(&mut self) {
        if self.last_check.elapsed() > self.ttl {
            self.cache.clear();
            self.last_check = Instant::now();
        }
    }

    pub fn get(&mut self, digest: &TDigest) -> Option<DigestRemoteState> {
        self.clear_if_ttl_expires();
        self.cache.get(digest).copied()
    }

    pub fn put(&mut self, digest: TDigest, state: DigestRemoteState) {
        self.clear_if_ttl_expires();
        self.cache.put(digest, state);
    }
}

struct ActiveTransferState<T> {
    sender: tokio::sync::watch::Sender<Option<Result<Arc<T>, String>>>,
    receiver: tokio::sync::watch::Receiver<Option<Result<Arc<T>, String>>>,
}

impl<T> ActiveTransferState<T> {
    fn new() -> Self {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        Self { sender, receiver }
    }
}

struct ActiveTransferRegistry<T> {
    active: Mutex<HashMap<TDigest, Arc<ActiveTransferState<T>>>>,
}

impl<T> ActiveTransferRegistry<T> {
    fn new() -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
        }
    }

    // Only coalesce work while a same-digest ByteStream transfer is active.
    // Completed transfers are removed immediately; this is not a cache.
    fn enter(&self, digest: TDigest) -> ActiveTransfer<'_, T> {
        let mut active = self.active.lock().unwrap();
        if let Some(state) = active.get(&digest) {
            return ActiveTransfer::Follower(state.dupe());
        }

        let state = Arc::new(ActiveTransferState::new());
        active.insert(digest.clone(), state.dupe());
        ActiveTransfer::Leader(ActiveTransferLeader {
            registry: self,
            digest,
            state,
            completed: false,
        })
    }

    async fn wait(state: Arc<ActiveTransferState<T>>) -> anyhow::Result<Arc<T>> {
        let mut receiver = state.receiver.clone();
        loop {
            if let Some(result) = receiver.borrow().clone() {
                return result.map_err(|err| anyhow::anyhow!(err));
            }
            receiver
                .changed()
                .await
                .context("active transfer completed without a result")?;
        }
    }

    fn complete(
        &self,
        digest: &TDigest,
        state: &Arc<ActiveTransferState<T>>,
        result: Result<Arc<T>, String>,
    ) {
        let _unused = state.sender.send(Some(result));
        let mut active = self.active.lock().unwrap();
        if active
            .get(digest)
            .is_some_and(|active_state| Arc::ptr_eq(active_state, state))
        {
            active.remove(digest);
        }
    }
}

enum ActiveTransfer<'a, T> {
    Leader(ActiveTransferLeader<'a, T>),
    Follower(Arc<ActiveTransferState<T>>),
}

struct ActiveTransferLeader<'a, T> {
    registry: &'a ActiveTransferRegistry<T>,
    digest: TDigest,
    state: Arc<ActiveTransferState<T>>,
    completed: bool,
}

impl<T> ActiveTransferLeader<'_, T> {
    fn finish(mut self, result: anyhow::Result<T>) -> anyhow::Result<Arc<T>> {
        self.completed = true;
        match result {
            Ok(value) => {
                let value = Arc::new(value);
                self.registry
                    .complete(&self.digest, &self.state, Ok(value.dupe()));
                Ok(value)
            }
            Err(err) => {
                let err = format!("{err:#}");
                self.registry
                    .complete(&self.digest, &self.state, Err(err.clone()));
                Err(anyhow::anyhow!(err))
            }
        }
    }
}

impl<T> Drop for ActiveTransferLeader<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            self.registry.complete(
                &self.digest,
                &self.state,
                Err("active transfer was cancelled before completion".to_owned()),
            );
        }
    }
}

enum ActiveDownloadResult {
    Bytes(Vec<u8>),
    File(PathBuf),
}

fn download_output_options(is_executable: bool) -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        if is_executable {
            opts.mode(0o755);
        } else {
            opts.mode(0o644);
        }
    }
    opts
}

async fn read_active_download_file(path: &PathBuf) -> anyhow::Result<Vec<u8>> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("Error opening active download source {}", path.display()))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .await
        .with_context(|| format!("Error reading active download source {}", path.display()))?;
    Ok(data)
}

async fn active_download_result_to_bytes(result: &ActiveDownloadResult) -> anyhow::Result<Vec<u8>> {
    match result {
        ActiveDownloadResult::Bytes(data) => Ok(data.clone()),
        ActiveDownloadResult::File(path) => read_active_download_file(path).await,
    }
}

async fn active_download_result_into_bytes(
    result: Arc<ActiveDownloadResult>,
) -> anyhow::Result<Vec<u8>> {
    match Arc::try_unwrap(result) {
        Ok(ActiveDownloadResult::Bytes(data)) => Ok(data),
        Ok(ActiveDownloadResult::File(path)) => read_active_download_file(&path).await,
        Err(result) => active_download_result_to_bytes(&result).await,
    }
}

async fn write_active_download_result_to_file(
    result: &ActiveDownloadResult,
    output_path: &str,
    is_executable: bool,
) -> anyhow::Result<()> {
    match result {
        ActiveDownloadResult::File(source_path) if source_path == &PathBuf::from(output_path) => {
            Ok(())
        }
        ActiveDownloadResult::Bytes(data) => {
            let mut file = download_output_options(is_executable)
                .open(output_path)
                .await
                .context("Error opening")?;
            file.write_all(data)
                .await
                .with_context(|| format!("Error writing active download to {output_path}"))?;
            file.flush().await.context("Error flushing")?;
            Ok(())
        }
        ActiveDownloadResult::File(source_path) => {
            let mut source = tokio::fs::File::open(source_path).await.with_context(|| {
                format!(
                    "Error opening active download source {}",
                    source_path.display()
                )
            })?;
            let mut file = download_output_options(is_executable)
                .open(output_path)
                .await
                .context("Error opening")?;
            tokio::io::copy(&mut source, &mut file)
                .await
                .with_context(|| format!("Error copying active download to {output_path}"))?;
            file.flush().await.context("Error flushing")?;
            Ok(())
        }
    }
}

pub struct REClient {
    runtime_opts: RERuntimeOpts,
    grpc_clients: Arc<GRPCClients>,
    capabilities: RECapabilities,
    names: BlobNames,
    // buck2 calls find_missing for same blobs
    find_missing_cache: Mutex<FindMissingCache>,
    bystream_compressor: Option<Compressor>,
    batch_update_compressor: Option<Compressor>,
    local_chunk_cache: Option<LocalChunkCache>,
    active_uploads: ActiveTransferRegistry<()>,
    active_downloads: ActiveTransferRegistry<ActiveDownloadResult>,
}

impl Drop for REClient {
    fn drop(&mut self) {
        // Important we have a drop implementation since the real one does, and we
        // don't want errors coming from the stub not having one
    }
}

/// Information on components of a batch upload.
/// Used to defer reading of NamedDigest contents till
/// actual execution of upload and prevent opening too many
/// files at the same time.
enum BatchUploadRequest {
    Blob(InlinedBlobWithDigest),
    File(NamedDigest),
}

impl BatchUploadRequest {
    fn digest(&self) -> &TDigest {
        match self {
            BatchUploadRequest::Blob(blob) => &blob.digest,
            BatchUploadRequest::File(file) => &file.digest,
        }
    }
}

/// Builds up a vector of batch upload requests based upon the maximum allowed message size.
#[derive(Default)]
struct BatchUploadReqAggregator {
    max_msg_size: i64,
    curr_req: Vec<BatchUploadRequest>,
    requests: Vec<Vec<BatchUploadRequest>>,
    curr_request_size: i64,
}

impl BatchUploadReqAggregator {
    pub fn new(max_msg_size: usize) -> Self {
        BatchUploadReqAggregator {
            max_msg_size: max_msg_size as i64,
            ..Default::default()
        }
    }

    pub fn push(&mut self, req: BatchUploadRequest) {
        let size_in_bytes = req.digest().size_in_bytes;

        // As an optimization, we can silently skip uploading empty blobs
        if size_in_bytes == 0 {
            return;
        }

        self.curr_request_size += size_in_bytes;

        if self.curr_request_size > self.max_msg_size {
            self.requests.push(std::mem::take(&mut self.curr_req));
            self.curr_request_size = size_in_bytes;
        }
        self.curr_req.push(req);
    }

    pub fn done(mut self) -> Vec<Vec<BatchUploadRequest>> {
        if !self.curr_req.is_empty() {
            self.requests.push(std::mem::take(&mut self.curr_req));
        }
        self.requests
    }
}

/// Returns true if an `io::Error` indicates a transport-level disruption that
/// a fresh connection can recover from.
fn is_transient_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::TimedOut
    )
}

/// Returns true if an error is a transient connection/transport error worth
/// retrying. Walks the error chain checking for:
///   - `tonic::Status` with codes the gRPC retry policy treats as transient
///     (Unavailable, ResourceExhausted, Aborted, Cancelled)
///   - `io::Error` of a kind that indicates a transport-level disruption
///     (BrokenPipe, ConnectionReset/Aborted, UnexpectedEof, TimedOut)
///   - `h2::Error` wrapping such an `io::Error`. `h2::Error` does not
///     implement `source()`, so the inner `io::Error` never appears as its
///     own link in the chain; tonic also maps these errors to
///     `Code::Unknown`. Body errors on an established connection (for
///     example a TCP reset during a `BatchReadBlobs` response) take this
///     path and need the explicit downcast.
///   - a request the server refused, see `is_refused_by_server`.
///
/// `tonic::transport::Error` is not matched directly — its transient subset
/// surfaces as an `io::Error` somewhere in the chain, which we catch above.
/// Non-transient transport errors (TLS handshake, invalid URI) do not have
/// an `io::Error` source, so they correctly do not retry.
fn is_retryable(err: &anyhow::Error) -> bool {
    if is_refused_by_server(err) {
        return true;
    }
    for cause in err.chain() {
        if let Some(status) = cause.downcast_ref::<tonic::Status>() {
            match status.code() {
                tonic::Code::Unavailable
                | tonic::Code::ResourceExhausted
                | tonic::Code::Aborted
                | tonic::Code::Cancelled => return true,
                _ => {}
            }
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if is_transient_io_error(io_err) {
                return true;
            }
        }
        if let Some(h2_err) = cause.downcast_ref::<h2::Error>() {
            if let Some(io_err) = h2_err.get_io() {
                if is_transient_io_error(io_err) {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns true for a request the server refused without processing it: one
/// above the last stream ID of a graceful GOAWAY, which load balancers such as
/// nginx and AWS ALB send to recycle a connection, or one reset with
/// REFUSED_STREAM. Sending it again is safe, see
/// <https://www.rfc-editor.org/rfc/rfc9113#section-8.7>. tonic reports the
/// GOAWAY case as INTERNAL, so it has to be recognized from the `h2::Error`.
fn is_refused_by_server(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<h2::Error>().is_some_and(|error| {
            error.is_remote()
                && ((error.is_go_away() && error.reason() == Some(h2::Reason::NO_ERROR))
                    || error.reason() == Some(h2::Reason::REFUSED_STREAM))
        })
    })
}

fn tonic_status_rpc_status(status: &tonic::Status) -> Option<Status> {
    if status.details().is_empty() {
        return None;
    }

    Status::decode(status.details()).ok()
}

fn tonic_status_indicates_broken_connection(status: &tonic::Status) -> bool {
    if !matches!(
        status.code(),
        tonic::Code::Unavailable
            | tonic::Code::Unknown
            | tonic::Code::Internal
            | tonic::Code::DeadlineExceeded
    ) {
        return false;
    }

    let message = status.message().to_ascii_lowercase();
    message.contains("transport error")
        || message.contains("connection reset")
        || message.contains("connection refused")
        || message.contains("connection closed")
        || message.contains("connection error")
        || message.contains("broken pipe")
        || message.contains("http2")
        || message.contains("io error")
}

fn re_client_error_from_tonic_status(status: &tonic::Status) -> REClientError {
    let rpc_status = tonic_status_rpc_status(status);
    let mut message = status.message().to_owned();
    let mut group = if tonic_status_indicates_broken_connection(status) {
        TCodeReasonGroup::RE_CONNECTION
    } else {
        TCodeReasonGroup::UNKNOWN
    };

    if let Some(rpc_status) = &rpc_status {
        let rpc_group = group_for_rpc_status(rpc_status);
        if group == TCodeReasonGroup::UNKNOWN {
            group = rpc_group;
        }
        let rpc_message = format_rpc_status_message(rpc_status);
        if !rpc_message.is_empty() {
            message = rpc_message;
        }
    } else if status.code() == tonic::Code::ResourceExhausted && message_indicates_quota(&message) {
        group = TCodeReasonGroup::USER_QUOTA;
    }

    REClientError {
        code: tcode_from_grpc_code(status.code()),
        message,
        group,
    }
}

fn tonic_status_from_io_error(error: &io::Error) -> Option<&tonic::Status> {
    let source = error.get_ref()?;
    if let Some(status) = source.downcast_ref::<tonic::Status>() {
        return Some(status);
    }

    let mut current = source.source();
    while let Some(source) = current {
        if let Some(status) = source.downcast_ref::<tonic::Status>() {
            return Some(status);
        }
        current = source.source();
    }
    None
}

/// Attaches an RE classification to gRPC errors, preserving the original chain
/// and any existing `REClientError` classification.
fn normalize_re_error(err: anyhow::Error) -> anyhow::Error {
    if err.downcast_ref::<REClientError>().is_some() {
        return err;
    }
    let Some(status) = err.chain().find_map(|cause| {
        cause.downcast_ref::<tonic::Status>().or_else(|| {
            // `io::Error::source()` skips the wrapped error itself.
            cause
                .downcast_ref::<std::io::Error>()?
                .get_ref()?
                .downcast_ref::<tonic::Status>()
        })
    }) else {
        return err;
    };
    let re_error = re_client_error_from_tonic_status(status);
    err.context(re_error)
}

const INITIAL_DELAY: Duration = Duration::from_millis(100);
const MAX_DELAY: Duration = Duration::from_secs(5);
/// Upper bound of the jitter added to every delay, to avoid synchronized retry
/// storms across concurrent in-flight requests.
const MAX_JITTER: Duration = Duration::from_millis(50);

fn delay_with_jitter(delay: Duration) -> Duration {
    use rand::RngExt;

    let jitter = rand::rng().random_range(0..MAX_JITTER.as_millis() as u64);
    delay + Duration::from_millis(jitter)
}

/// Retry an RPC on transient connection errors and classify its final error.
///
/// On retryable failure, the closure is called again from scratch — acquiring
/// a fresh connection from the pool, rebuilding the request, etc. Up to 5
/// attempts with exponential backoff (100ms, 200ms, 400ms, 800ms — capped at
/// 5s) plus 0–50ms of jitter to avoid synchronized retry storms across
/// concurrent in-flight requests.
async fn retry<F, Fut, T>(f: F) -> anyhow::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    const MAX_ATTEMPTS: u32 = 5;

    let mut delay = INITIAL_DELAY;
    for attempt in 1..=MAX_ATTEMPTS {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if is_retryable(&e) && attempt < MAX_ATTEMPTS => {
                let sleep_for = delay_with_jitter(delay);
                tracing::debug!(
                    "Transient error (attempt {}/{}), retrying in {:?}: {:#}",
                    attempt,
                    MAX_ATTEMPTS,
                    sleep_for,
                    e
                );
                tokio::time::sleep(sleep_for).await;
                delay = (delay * 2).min(MAX_DELAY);
            }
            Err(e) => return Err(normalize_re_error(e)),
        }
    }
    unreachable!()
}

/// Retries attempted after a failure on the execution stream or of the execution
/// itself, matching Bazel's `--remote_retries` default. A resume is cheap —
/// `WaitExecution` reattaches rather than re-running — but a restart re-runs the
/// action, so one the server keeps failing runs one more time than this.
const MAX_EXECUTION_RETRIES: u32 = 5;

/// Free function so a resumed execution stream can open its own call without
/// borrowing an `REClient`.
async fn execution_client_for(
    pool: &ChannelPool,
    engine_address: &str,
    interceptor: &InjectHeadersInterceptor,
) -> anyhow::Result<ExecutionClient<GrpcService>> {
    let channel = pool.get(engine_address).await?;
    Ok(ExecutionClient::new(InterceptedService::new(
        channel,
        interceptor.dupe(),
    )))
}

/// Resumes that report nothing before the stream is treated as broken.
const MAX_EMPTY_RESUMES: u32 = 5;

/// Decodes one `Operation` from an execution stream into a progress event.
fn decode_execute_operation(
    msg: Operation,
    cas_ttl_secs: i64,
) -> anyhow::Result<ExecuteWithProgressResponse> {
    if !msg.done {
        let meta = ExecuteOperationMetadata::decode(&msg.metadata.unwrap_or_default().value[..])?;

        let stage = match execution_stage::Value::try_from(meta.stage) {
            Ok(execution_stage::Value::Unknown) => Stage::UNKNOWN,
            Ok(execution_stage::Value::CacheCheck) => Stage::CACHE_CHECK,
            Ok(execution_stage::Value::Queued) => Stage::QUEUED,
            Ok(execution_stage::Value::Executing) => Stage::EXECUTING,
            Ok(execution_stage::Value::Completed) => Stage::COMPLETED,
            _ => Stage::UNKNOWN,
        };

        return Ok(ExecuteWithProgressResponse {
            stage,
            execute_response: None,
            ..Default::default()
        });
    }

    match msg
        .result
        .context("Missing `result` when message was `done`")?
    {
        OpResult::Error(rpc_status) => Err(REClientError {
            code: TCode(rpc_status.code),
            message: rpc_status.message,
            group: TCodeReasonGroup::UNKNOWN,
        }
        .into()),
        OpResult::Response(any) => {
            let execute_response_grpc: GExecuteResponse = GExecuteResponse::decode(&any.value[..])?;

            check_status(execute_response_grpc.status.unwrap_or_default())?;

            let action_result = execute_response_grpc
                .result
                .with_context(|| "The action result is not defined.")?;

            let action_result = convert_action_result(action_result, cas_ttl_secs)?;

            let execute_response = ExecuteResponse {
                action_result,
                action_result_digest: TDigest::default(),
                action_result_ttl: cas_ttl_secs,
                status: TStatus {
                    code: TCode::OK,
                    message: execute_response_grpc.message,
                    ..Default::default()
                },
                cached_result: execute_response_grpc.cached_result,
                action_digest: Default::default(), // Filled in by the caller.
            };

            Ok(ExecuteWithProgressResponse {
                stage: Stage::COMPLETED,
                execute_response: Some(execute_response),
                ..Default::default()
            })
        }
    }
}

/// Returns true if a server finishing an operation with `code` is worth running
/// the action again for. A finished operation's status can be the action's own:
/// `DEADLINE_EXCEEDED` is its timeout and would recur, and `RESOURCE_EXHAUSTED`
/// can be the action asking for more than any worker offers, where running it
/// again only adds load. A command that exits non-zero never gets here — REAPI
/// reports it with an `OK` status.
fn is_transient_execution_status(code: TCode) -> bool {
    matches!(
        code,
        TCode::UNAVAILABLE | TCode::ABORTED | TCode::UNKNOWN | TCode::INTERNAL
    )
}

struct ExecutionStreamState<F> {
    /// Opens the message stream for the operation it is given.
    open: F,
    /// Which operation to open a stream for: `None` starts a fresh `Execute`,
    /// `Some(name)` resumes that one with `WaitExecution`. Empty until the server
    /// names the operation, and emptied again if the server loses it or finishes
    /// it with a transient failure.
    operation: Option<String>,
    /// Per-action and never replenished, so a long enough action can exhaust it
    /// on unrelated failures it made progress between.
    retries_left: u32,
    /// Resumes since the last message arrived. `WaitExecution` must respond
    /// immediately with the operation's current status, so a resume that yields
    /// nothing at all means the server is misbehaving, and only those are capped.
    /// A long action closing and resuming repeatedly resets this every time.
    empty_resumes: u32,
    delay: Duration,
    /// The response has been delivered, so there is nothing left to read and
    /// reopening the call would only produce a second one.
    done: bool,
}

/// Streams progress events for one action, resuming across a broken connection.
///
/// Follows Bazel's `GrpcRemoteExecutor`: `Execute` starts the action, and once
/// the server has named the operation, `WaitExecution` resumes it rather than
/// re-queueing. `NOT_FOUND` means the server lost the operation, so start over
/// with `Execute`. A stream that ends cleanly without a response is not an
/// error — REAPI allows it when execution outlives a connection — so resuming
/// from one does not spend the retry budget, only the separate cap on resumes
/// that report nothing at all. An operation the server finishes with a
/// transient failure is also started over with `Execute`, and that does spend
/// the budget.
fn execution_progress_stream<S, F, Fut>(
    open: F,
    cas_ttl_secs: i64,
) -> impl Stream<Item = anyhow::Result<ExecuteWithProgressResponse>>
where
    S: Stream<Item = Result<Operation, tonic::Status>> + Unpin,
    F: Fn(Option<String>) -> Fut,
    Fut: Future<Output = anyhow::Result<S>>,
{
    let state = ExecutionStreamState {
        open,
        operation: None,
        retries_left: MAX_EXECUTION_RETRIES,
        empty_resumes: 0,
        delay: INITIAL_DELAY,
        done: false,
    };

    futures::stream::try_unfold(
        (None::<S>, state),
        move |(mut stream, mut state)| async move {
            loop {
                if state.done {
                    return Ok(None);
                }

                let live = match &mut stream {
                    Some(live) => live,
                    None => match (state.open)(state.operation.clone()).await {
                        Ok(opened) => stream.insert(opened),
                        Err(err) => {
                            let err = match &state.operation {
                                Some(name) => {
                                    err.context(format!("Failed to resume remote execution {name}"))
                                }
                                None => err.context("Failed to start remote execution"),
                            };
                            state.wait_to_retry(err).await?;
                            continue;
                        }
                    },
                };

                match live.try_next().await {
                    Ok(Some(msg)) => {
                        if !msg.name.is_empty() {
                            state.operation = Some(msg.name.clone());
                        }
                        state.empty_resumes = 0;
                        match decode_execute_operation(msg, cas_ttl_secs) {
                            Ok(response) => {
                                state.done = response.execute_response.is_some();
                                return Ok(Some((response, (stream, state))));
                            }
                            Err(err) => {
                                let Some(code) = err
                                    .downcast_ref::<REClientError>()
                                    .map(|e| e.code)
                                    .filter(|&code| is_transient_execution_status(code))
                                else {
                                    return Err(err);
                                };
                                // Resuming a finished operation would only report the
                                // same failure.
                                state.operation = None;
                                stream = None;
                                let err = err.context(format!(
                                    "Server failed the execution with status {:?}",
                                    tonic::Code::from(code.0)
                                ));
                                state.back_off(err).await?;
                            }
                        }
                    }
                    Ok(None) => {
                        let Some(operation) = &state.operation else {
                            return Err(anyhow::anyhow!(
                                "Remote server error: execution request terminated with no result"
                            ));
                        };
                        // Not charged to the retry budget: REAPI allows execution to
                        // outlive a connection, so closing and resuming is normal for
                        // a long action and budgeting it would kill exactly the
                        // actions it exists for.
                        if state.empty_resumes == MAX_EMPTY_RESUMES {
                            return Err(anyhow::anyhow!(
                                "Remote server error: execution of {operation} was resumed \
                                 {MAX_EMPTY_RESUMES} times without the server reporting anything"
                            ));
                        }
                        state.empty_resumes += 1;
                        tracing::debug!(
                            "Remote execution stream for {} closed before completing, resuming",
                            operation
                        );
                        stream = None;
                    }
                    Err(status) => {
                        let err = anyhow::Error::new(status).context("RE channel error");
                        stream = None;
                        state.wait_to_retry(err).await?;
                    }
                }
            }
        },
    )
}

impl<F> ExecutionStreamState<F> {
    /// Spends one retry and waits out the backoff, or gives the error back to the
    /// caller if the budget is spent or the failure is not worth another attempt.
    /// Retrying itself is the caller's job.
    async fn wait_to_retry(&mut self, err: anyhow::Error) -> anyhow::Result<()> {
        let code = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<tonic::Status>())
            .map(|status| status.code());

        // Only meaningful while resuming, where it means the server no longer
        // knows the operation and REAPI says to start over. Answering a fresh
        // `Execute` this way is permanent — a bad instance name, or an endpoint
        // with no execution service — and retrying cannot change it.
        let operation_lost = self.operation.is_some()
            && matches!(
                code,
                Some(tonic::Code::NotFound | tonic::Code::Unimplemented)
            );
        if operation_lost {
            self.operation = None;
        }

        let retryable = operation_lost
            || is_retryable(&err)
            // Only while resuming: starting over re-runs the action, and REAPI
            // defines `DEADLINE_EXCEEDED` there as the action's own timeout.
            || (self.operation.is_some() && code == Some(tonic::Code::DeadlineExceeded));

        if !retryable {
            return Err(err);
        }
        self.back_off(err).await
    }

    /// Spends one retry and waits out the backoff, or gives the error back to the
    /// caller once the budget is spent.
    async fn back_off(&mut self, err: anyhow::Error) -> anyhow::Result<()> {
        if self.retries_left == 0 {
            return Err(err);
        }
        self.retries_left -= 1;

        let sleep_for = delay_with_jitter(self.delay);
        self.delay = (self.delay * 2).min(MAX_DELAY);
        tracing::warn!(
            "Remote execution failed (retry {}/{}), retrying in {:?}: {:#}",
            MAX_EXECUTION_RETRIES - self.retries_left,
            MAX_EXECUTION_RETRIES,
            sleep_for,
            err
        );
        tokio::time::sleep(sleep_for).await;
        Ok(())
    }
}

impl REClient {
    fn new(
        runtime_opts: RERuntimeOpts,
        grpc_clients: GRPCClients,
        capabilities: RECapabilities,
        names: BlobNames,
        bystream_compressor: Option<Compressor>,
        batch_update_compressor: Option<Compressor>,
        local_chunk_cache: Option<LocalChunkCache>,
    ) -> Self {
        let cas_ttl_secs = runtime_opts.cas_ttl_secs;
        REClient {
            runtime_opts,
            grpc_clients: Arc::new(grpc_clients),
            capabilities,
            names,
            find_missing_cache: Mutex::new(FindMissingCache {
                cache: LruCache::new(NonZeroUsize::new(500_000).unwrap()),
                ttl: Duration::from_secs(cas_ttl_secs.max(0) as u64),
                last_check: Instant::now(),
            }),
            bystream_compressor,
            batch_update_compressor,
            local_chunk_cache,
            active_uploads: ActiveTransferRegistry::new(),
            active_downloads: ActiveTransferRegistry::new(),
        }
    }

    pub fn action_cache_update_enabled(&self) -> Option<bool> {
        self.capabilities.action_cache_update_enabled
    }

    pub fn get_action_result<'a>(
        &'a self,
        metadata: &RemoteExecutionMetadata,
        request: ActionResultRequest,
    ) -> impl Future<Output = anyhow::Result<ActionResultResponse>> + Send + use<'a> {
        let re_request = self.names.get_action_result(&request.digest);
        let metadata = metadata.clone();
        async move {
            let re_request = re_request?;
            let res = retry_grpc_request_with_client_reconnect(
                self.grpc_clients.clone(),
                GrpcClientKind::ActionCache,
                self.runtime_opts.retries,
                Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
                || {
                    let grpc_clients = self.grpc_clients.clone();
                    let metadata = metadata.clone();
                    let re_request = re_request.clone();
                    async move {
                        let mut client = grpc_clients.action_cache_client().await?;
                        client
                            .get_action_result(with_re_metadata_timeout(
                                re_request,
                                metadata,
                                self.runtime_opts.use_fbcode_metadata,
                                self.runtime_opts.grpc_request_timeout,
                            ))
                            .await
                            .map_err(anyhow::Error::from)
                    }
                },
            )
            .await?;

            Ok(ActionResultResponse {
                action_result: convert_action_result(
                    res.into_inner(),
                    self.runtime_opts.cas_ttl_secs,
                )?,
                ttl: self.runtime_opts.cas_ttl_secs,
            })
        }
    }

    pub fn write_action_result<'a>(
        &'a self,
        metadata: &RemoteExecutionMetadata,
        request: &WriteActionResultRequest,
    ) -> impl Future<Output = anyhow::Result<WriteActionResultResponse>> + Send + use<'a> {
        let action_result = convert_t_action_result2(&request.action_result);
        let action_digest = request.action_digest.clone();
        let metadata = metadata.clone();
        async move {
            let re_request = self
                .names
                .update_action_result(&action_digest, action_result?)?;
            let res = retry_grpc_request_with_client_reconnect(
                self.grpc_clients.clone(),
                GrpcClientKind::ActionCache,
                self.runtime_opts.retries,
                Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
                || {
                    let grpc_clients = self.grpc_clients.clone();
                    let metadata = metadata.clone();
                    let re_request = re_request.clone();
                    async move {
                        let mut client = grpc_clients.action_cache_client().await?;
                        client
                            .update_action_result(with_re_metadata_timeout(
                                re_request,
                                metadata,
                                self.runtime_opts.use_fbcode_metadata,
                                self.runtime_opts.grpc_request_timeout,
                            ))
                            .await
                            .map_err(anyhow::Error::from)
                    }
                },
            )
            .await?;

            Ok(WriteActionResultResponse {
                actual_action_result: convert_action_result(
                    res.into_inner(),
                    self.runtime_opts.cas_ttl_secs,
                )?,
                ttl_seconds: self.runtime_opts.cas_ttl_secs,
            })
        }
    }

    pub async fn execute_with_progress(
        &self,
        metadata: &RemoteExecutionMetadata,
        mut execute_request: ExecuteRequest,
    ) -> anyhow::Result<BoxStream<'static, anyhow::Result<ExecuteWithProgressResponse>>> {
        // TODO(aloiscochard): Map those properly in the request
        // use crate::proto::build::bazel::remote::execution::v2::ExecutionPolicy;

        let execution_priority = execute_request
            .execution_policy
            .as_ref()
            .map(|ep| ep.priority)
            .unwrap_or_default();
        let pool = self.grpc_clients.pool.dupe();
        let interceptor = self.grpc_clients.interceptor.dupe();
        let engine_address = self.grpc_clients.engine_address.clone();
        let use_fbcode_metadata = self.runtime_opts.use_fbcode_metadata;
        let request = GExecuteRequest {
            skip_cache_lookup: execute_request.skip_cache_lookup,
            execution_policy: Some(ExecutionPolicy {
                priority: execution_priority,
            }),
            results_cache_policy: Some(ResultsCachePolicy { priority: 0 }),
            ..self.names.execute(&execute_request.action_digest)?
        };

        let owned_metadata = metadata.clone();
        let open = move |resume: Option<String>| {
            let pool = pool.dupe();
            let interceptor = interceptor.dupe();
            let engine_address = engine_address.clone();
            let metadata = owned_metadata.clone();
            let request = request.clone();

            async move {
                let mut client = execution_client_for(&pool, &engine_address, &interceptor).await?;

                let stream = match resume {
                    Some(name) => client
                        .wait_execution(with_re_metadata(
                            WaitExecutionRequest { name },
                            &metadata,
                            use_fbcode_metadata,
                        ))
                        .await?
                        .into_inner(),
                    None => client
                        .execute(with_re_metadata(request, &metadata, use_fbcode_metadata))
                        .await?
                        .into_inner(),
                };

                anyhow::Ok(stream)
            }
        };

        let stream = execution_progress_stream(open, self.runtime_opts.cas_ttl_secs)
            .map_err(normalize_re_error);

        // We fill in the action digest a little later here. We do it this way so we don't have to
        // clone the execute_request into every future we create above.

        let stream = stream.map(move |mut r| {
            match &mut r {
                Ok(ExecuteWithProgressResponse {
                    execute_response: Some(response),
                    ..
                }) => {
                    response.action_digest = std::mem::take(&mut execute_request.action_digest);
                }
                _ => {}
            };

            r
        });

        Ok(stream.boxed())
    }

    pub fn upload<'a>(
        &'a self,
        metadata: &RemoteExecutionMetadata,
        request: UploadRequest,
    ) -> impl Future<Output = anyhow::Result<UploadResponse>> + Send + use<'a> {
        let metadata = metadata.clone();
        async move {
            let (request, spliced_digests) = self
                .upload_chunked_inlined_blobs(metadata.clone(), request)
                .await?;
            let (request, file_spliced_digests) =
                self.upload_chunked_files(metadata.clone(), request).await?;
            let response = self.upload_direct(metadata, request).await?;
            self.mark_digests_exist_on_remote(spliced_digests);
            self.mark_digests_exist_on_remote(file_spliced_digests);

            Ok(response)
        }
    }

    async fn upload_chunked_inlined_blobs(
        &self,
        metadata: RemoteExecutionMetadata,
        mut request: UploadRequest,
    ) -> anyhow::Result<(UploadRequest, Vec<TDigest>)> {
        let Some(config) = self.fast_cdc_2020_upload_config() else {
            return Ok((request, Vec::new()));
        };

        let inlined_blobs = request.inlined_blobs_with_digest.take().unwrap_or_default();
        if inlined_blobs.is_empty() {
            return Ok((request, Vec::new()));
        }

        let mut remaining_blobs = Vec::new();
        let mut spliced_digests = Vec::new();

        for blob in inlined_blobs {
            if blob.digest.size_in_bytes <= 0
                || blob.digest.size_in_bytes as u64 <= config.chunking_threshold_bytes()
            {
                remaining_blobs.push(blob);
                continue;
            }

            let Some(digest_function) = self
                .names
                .digest_function_of(&blob.digest)
                .map(DigestFunction::to_grpc)
            else {
                tracing::debug!(
                    digest = %blob.digest,
                    "Skipping FastCDC chunked upload because the digest function is ambiguous"
                );
                remaining_blobs.push(blob);
                continue;
            };

            let chunked_digest = blob.digest.clone();
            let chunks = chunk_inlined_blob_fast_cdc_2020(&blob, &config, digest_function)
                .with_context(|| format!("Failed to chunk `{chunked_digest}` for upload"))?;
            if chunks.is_empty() {
                remaining_blobs.push(blob);
                continue;
            }

            self.upload_fast_cdc_chunks(
                metadata.clone(),
                chunked_digest.clone(),
                chunks,
                &config,
                digest_function,
            )
            .await?;
            spliced_digests.push(chunked_digest);
        }

        request.inlined_blobs_with_digest = if remaining_blobs.is_empty() {
            None
        } else {
            Some(remaining_blobs)
        };
        Ok((request, spliced_digests))
    }

    async fn upload_chunked_files(
        &self,
        metadata: RemoteExecutionMetadata,
        mut request: UploadRequest,
    ) -> anyhow::Result<(UploadRequest, Vec<TDigest>)> {
        let Some(config) = self.fast_cdc_2020_upload_config() else {
            return Ok((request, Vec::new()));
        };

        let files = request.files_with_digest.take().unwrap_or_default();
        if files.is_empty() {
            return Ok((request, Vec::new()));
        }

        let mut remaining_files = Vec::new();
        let mut spliced_digests = Vec::new();

        for file in files {
            if file.digest.size_in_bytes <= 0
                || file.digest.size_in_bytes as u64 <= config.chunking_threshold_bytes()
            {
                remaining_files.push(file);
                continue;
            }

            let Some(digest_function) = self
                .names
                .digest_function_of(&file.digest)
                .map(DigestFunction::to_grpc)
            else {
                tracing::debug!(
                    digest = %file.digest,
                    path = %file.name,
                    "Skipping FastCDC chunked upload because the digest function is ambiguous"
                );
                remaining_files.push(file);
                continue;
            };

            let chunked_digest = file.digest.clone();
            let path = file.name.clone();
            let chunk_config = config.clone();
            let chunks = tokio::task::spawn_blocking(move || {
                chunk_file_fast_cdc_2020(&path, &chunk_config, digest_function)
            })
            .await
            .context("FastCDC chunking task failed")?
            .with_context(|| format!("Failed to chunk `{chunked_digest}` for upload"))?;
            if chunks.is_empty() {
                remaining_files.push(file);
                continue;
            }

            self.upload_fast_cdc_chunks(
                metadata.clone(),
                chunked_digest.clone(),
                chunks,
                &config,
                digest_function,
            )
            .await?;
            spliced_digests.push(chunked_digest);
        }

        request.files_with_digest = if remaining_files.is_empty() {
            None
        } else {
            Some(remaining_files)
        };
        Ok((request, spliced_digests))
    }

    async fn upload_fast_cdc_chunks(
        &self,
        metadata: RemoteExecutionMetadata,
        blob_digest: TDigest,
        chunks: Vec<InlinedBlobWithDigest>,
        config: &FastCdc2020Config,
        digest_function: digest_function::Value,
    ) -> anyhow::Result<()> {
        let chunk_digests = chunks
            .iter()
            .map(|chunk| chunk.digest.clone())
            .collect::<Vec<_>>();
        self.write_fast_cdc_chunks_to_local_cache(&chunks, digest_function)
            .await;
        let missing = self
            .get_digests_ttl(
                &metadata,
                GetDigestsTtlRequest {
                    digests: chunk_digests.clone(),
                    is_for_upload: Some(true),
                    _dot_dot: (),
                },
            )
            .await?
            .digests_with_ttl
            .into_iter()
            .filter(|digest| digest.ttl == 0)
            .map(|digest| digest.digest)
            .collect::<HashSet<_>>();

        let mut uploaded = HashSet::new();
        let missing_chunks = chunks
            .into_iter()
            .filter(|chunk| missing.contains(&chunk.digest))
            .filter(|chunk| uploaded.insert(chunk.digest.clone()))
            .collect::<Vec<_>>();

        if !missing_chunks.is_empty() {
            self.upload_direct(
                metadata.clone(),
                UploadRequest {
                    inlined_blobs_with_digest: Some(missing_chunks),
                    upload_only_missing: false,
                    ..Default::default()
                },
            )
            .await?;
        }

        self.splice_blob(
            metadata,
            SpliceBlobRequest {
                blob_digest,
                chunk_digests,
                chunking_function: config.chunking_function(),
                ..Default::default()
            },
        )
        .await?;

        Ok(())
    }

    async fn write_fast_cdc_chunks_to_local_cache(
        &self,
        chunks: &[InlinedBlobWithDigest],
        digest_function: digest_function::Value,
    ) {
        let Some(cache) = &self.local_chunk_cache else {
            return;
        };

        for chunk in chunks {
            cache
                .write(&chunk.digest, &chunk.blob, Some(digest_function))
                .await;
        }
    }

    fn fast_cdc_2020_upload_config(&self) -> Option<FastCdc2020Config> {
        if !self.runtime_opts.remote_cache_chunking || !self.capabilities.blob_splice_supported {
            return None;
        }

        self.capabilities.fast_cdc_2020.clone()
    }

    fn fast_cdc_2020_download_config(&self) -> Option<FastCdc2020Config> {
        if !self.runtime_opts.remote_cache_chunking || !self.capabilities.blob_split_supported {
            return None;
        }

        self.capabilities.fast_cdc_2020.clone()
    }

    fn should_chunk_blob(&self, digest: &TDigest, config: &FastCdc2020Config) -> bool {
        digest.size_in_bytes > 0 && digest.size_in_bytes as u64 > config.chunking_threshold_bytes()
    }

    async fn upload_direct(
        &self,
        metadata: RemoteExecutionMetadata,
        request: UploadRequest,
    ) -> anyhow::Result<UploadResponse> {
        validate_upload_request_sizes(&request, self.capabilities.max_cas_blob_size_bytes)?;
        let uploaded_digests = upload_payload_digests(&request);
        let response = upload_impl(
            &self.names,
            request,
            self.bystream_compressor,
            self.batch_update_compressor,
            self.capabilities.max_total_batch_size,
            self.runtime_opts.remote_cache_compression_threshold,
            self.runtime_opts.max_concurrent_uploads_per_action,
            &self.active_uploads,
            |re_request| {
                let metadata = metadata.clone();
                async move {
                    retry_grpc_request_with_client_reconnect(
                        self.grpc_clients.clone(),
                        GrpcClientKind::Cas,
                        self.runtime_opts.retries,
                        Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
                        || {
                            let grpc_clients = self.grpc_clients.clone();
                            let metadata = metadata.clone();
                            let re_request = re_request.clone();
                            async move {
                                let mut cas_client = grpc_clients.cas_client().await?;
                                Ok(cas_client
                                    .batch_update_blobs(with_re_metadata_timeout(
                                        re_request,
                                        metadata,
                                        self.runtime_opts.use_fbcode_metadata,
                                        self.runtime_opts.grpc_request_timeout,
                                    ))
                                    .await?
                                    .into_inner())
                            }
                        },
                    )
                    .await
                }
            },
            |segments| {
                let metadata = metadata.clone();
                async move {
                    // The segments are streamed from the source and can't be sent again, so
                    // the retry around the whole upload in upload_impl restarts it. Replace
                    // a broken connection first, so the restart doesn't pick it again.
                    let result = async {
                        let mut bytestream_client = self.grpc_clients.bytestream_client().await?;
                        Ok(bytestream_client
                            .write(with_re_metadata(
                                segments,
                                &metadata,
                                self.runtime_opts.use_fbcode_metadata,
                            ))
                            .await?
                            .into_inner())
                    }
                    .await;
                    if let Err(err) = &result
                        && is_broken_connection_error(err)
                    {
                        self.grpc_clients
                            .reconnect_after_broken_connection(GrpcClientKind::ByteStream)
                            .await;
                    }
                    result
                }
            },
        )
        .await?;

        self.mark_digests_exist_on_remote(uploaded_digests);

        Ok(response)
    }

    fn mark_digests_exist_on_remote(&self, digests: impl IntoIterator<Item = TDigest>) {
        let mut find_missing_cache = self.find_missing_cache.lock().unwrap();
        for digest in digests {
            find_missing_cache.put(digest, DigestRemoteState::ExistsOnRemote);
        }
    }

    pub async fn split_blob(
        &self,
        metadata: RemoteExecutionMetadata,
        request: SplitBlobRequest,
    ) -> anyhow::Result<SplitBlobResponse> {
        validate_blob_split_supported(self.capabilities.blob_split_supported)?;

        let SplitBlobRequest {
            blob_digest,
            chunking_function,
            ..
        } = request;
        let request_chunking_function =
            preferred_split_blob_chunking_function(&self.capabilities, chunking_function);
        validate_chunking_function_supported(&self.capabilities, request_chunking_function)?;
        let request_chunking_function = chunking_function_to_grpc(request_chunking_function);
        let res: GSplitBlobResponse = retry_grpc_request_with_client_reconnect(
            self.grpc_clients.clone(),
            GrpcClientKind::Cas,
            self.runtime_opts.retries,
            Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
            || {
                let grpc_clients = self.grpc_clients.clone();
                let metadata = metadata.clone();
                let request = self
                    .names
                    .split_blob(&blob_digest, request_chunking_function);
                async move {
                    let mut client = grpc_clients.cas_client().await?;
                    client
                        .split_blob(with_re_metadata_timeout(
                            request?,
                            metadata,
                            self.runtime_opts.use_fbcode_metadata,
                            self.runtime_opts.grpc_request_timeout,
                        ))
                        .await
                        .map(|response| response.into_inner())
                        .map_err(anyhow::Error::from)
                }
            },
        )
        .await?;

        let chunking_function = chunking_function_from_grpc(res.chunking_function);
        Ok(SplitBlobResponse {
            chunk_digests: validate_split_blob_response(&tdigest_to(&blob_digest), res)?,
            chunking_function,
        })
    }

    pub async fn splice_blob(
        &self,
        metadata: RemoteExecutionMetadata,
        request: SpliceBlobRequest,
    ) -> anyhow::Result<SpliceBlobResponse> {
        validate_blob_splice_supported(self.capabilities.blob_splice_supported)?;

        let SpliceBlobRequest {
            blob_digest,
            chunk_digests,
            chunking_function,
            ..
        } = request;
        let chunk_digests = chunk_digests.iter().map(tdigest_to).collect::<Vec<_>>();
        validate_chunking_function_supported(&self.capabilities, chunking_function)?;
        let request_chunking_function = chunking_function_to_grpc(chunking_function);
        validate_chunk_digests_reconstruct_blob(
            "SpliceBlob request",
            &tdigest_to(&blob_digest),
            &chunk_digests,
        )?;

        let res: GSpliceBlobResponse = retry_grpc_request_with_client_reconnect(
            self.grpc_clients.clone(),
            GrpcClientKind::Cas,
            self.runtime_opts.retries,
            Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
            || {
                let grpc_clients = self.grpc_clients.clone();
                let metadata = metadata.clone();
                let request = self.names.splice_blob(
                    &blob_digest,
                    chunk_digests.clone(),
                    request_chunking_function,
                );
                async move {
                    let mut client = grpc_clients.cas_client().await?;
                    client
                        .splice_blob(with_re_metadata_timeout(
                            request?,
                            metadata,
                            self.runtime_opts.use_fbcode_metadata,
                            self.runtime_opts.grpc_request_timeout,
                        ))
                        .await
                        .map(|response| response.into_inner())
                        .map_err(anyhow::Error::from)
                }
            },
        )
        .await?;

        let blob_digest = validate_splice_blob_response_digest(&tdigest_to(&blob_digest), res)?;

        Ok(SpliceBlobResponse { blob_digest })
    }

    pub fn upload_blob_with_digest<'a>(
        &'a self,
        blob: Vec<u8>,
        digest: TDigest,
        metadata: &RemoteExecutionMetadata,
    ) -> impl Future<Output = anyhow::Result<TDigest>> + Send + use<'a> {
        let blob = InlinedBlobWithDigest {
            digest: digest.clone(),
            blob,
            ..Default::default()
        };
        let upload = self.upload(
            metadata,
            UploadRequest {
                inlined_blobs_with_digest: Some(vec![blob]),
                files_with_digest: None,
                directories: None,
                upload_only_missing: false,
                ..Default::default()
            },
        );
        async move {
            upload.await?;
            Ok(digest)
        }
    }

    pub fn download<'a>(
        &'a self,
        metadata: &RemoteExecutionMetadata,
        request: DownloadRequest,
    ) -> impl Future<Output = anyhow::Result<DownloadResponse>> + Send + use<'a> {
        let metadata = metadata.clone();
        async move {
            let (request, chunked_inlined_blobs) = self
                .download_chunked_blobs(metadata.clone(), request)
                .await?;
            let mut response = self.download_direct(metadata, request).await?;
            if !chunked_inlined_blobs.is_empty() {
                let mut chunked_inlined_blobs =
                    chunked_inlined_blobs.into_iter().collect::<HashMap<_, _>>();
                let direct_inlined_blobs = response.inlined_blobs.take().unwrap_or_default();
                let mut direct_inlined_blobs = direct_inlined_blobs.into_iter();
                let mut inlined_blobs = Vec::new();
                for index in 0..chunked_inlined_blobs.len() + direct_inlined_blobs.len() {
                    if let Some(chunked_blob) = chunked_inlined_blobs.remove(&index) {
                        inlined_blobs.push(chunked_blob);
                    } else if let Some(direct_blob) = direct_inlined_blobs.next() {
                        inlined_blobs.push(direct_blob);
                    }
                }
                response.inlined_blobs = Some(inlined_blobs);
            }

            Ok(response)
        }
    }

    async fn download_chunked_blobs(
        &self,
        metadata: RemoteExecutionMetadata,
        mut request: DownloadRequest,
    ) -> anyhow::Result<(DownloadRequest, Vec<(usize, InlinedDigestWithStatus)>)> {
        let Some(config) = self.fast_cdc_2020_download_config() else {
            return Ok((request, Vec::new()));
        };

        let inlined_digests = request.inlined_digests.take().unwrap_or_default();
        let file_digests = request.file_digests.take().unwrap_or_default();
        if inlined_digests.is_empty() && file_digests.is_empty() {
            return Ok((request, Vec::new()));
        }

        let mut remaining_inlined_digests = Vec::new();
        let mut chunked_inlined_blobs = Vec::new();
        for (index, digest) in inlined_digests.into_iter().enumerate() {
            if !self.should_chunk_blob(&digest, &config) {
                remaining_inlined_digests.push(digest);
                continue;
            }

            let blob = self
                .download_fast_cdc_blob(metadata.clone(), digest.clone(), &config)
                .await?;
            chunked_inlined_blobs.push((
                index,
                InlinedDigestWithStatus {
                    digest,
                    status: tstatus_ok(),
                    blob,
                },
            ));
        }

        let mut remaining_file_digests = Vec::new();
        for file in file_digests {
            if !self.should_chunk_blob(&file.named_digest.digest, &config) {
                remaining_file_digests.push(file);
                continue;
            }

            self.download_fast_cdc_file(metadata.clone(), file, &config)
                .await?;
        }

        request.inlined_digests = if remaining_inlined_digests.is_empty() {
            None
        } else {
            Some(remaining_inlined_digests)
        };
        request.file_digests = if remaining_file_digests.is_empty() {
            None
        } else {
            Some(remaining_file_digests)
        };

        Ok((request, chunked_inlined_blobs))
    }

    async fn download_fast_cdc_blob(
        &self,
        metadata: RemoteExecutionMetadata,
        digest: TDigest,
        config: &FastCdc2020Config,
    ) -> anyhow::Result<Vec<u8>> {
        let split = self
            .split_blob(
                metadata.clone(),
                SplitBlobRequest {
                    blob_digest: digest.clone(),
                    chunking_function: config.chunking_function(),
                    ..Default::default()
                },
            )
            .await?;
        let chunk_digests = split.chunk_digests;
        let chunk_blobs = self
            .download_fast_cdc_chunks(metadata, &chunk_digests)
            .await?;

        let mut blob = Vec::new();
        for chunk_digest in chunk_digests {
            let chunk_blob = chunk_blobs
                .get(&chunk_digest)
                .with_context(|| format!("Chunked download missing chunk `{chunk_digest}`"))?;
            blob.extend_from_slice(chunk_blob);
        }
        validate_downloaded_blob(
            &digest,
            &blob,
            self.names
                .digest_function_of(&digest)
                .map(DigestFunction::to_grpc),
        )?;

        Ok(blob)
    }

    async fn download_fast_cdc_chunks(
        &self,
        metadata: RemoteExecutionMetadata,
        chunk_digests: &[TDigest],
    ) -> anyhow::Result<HashMap<TDigest, Vec<u8>>> {
        let mut chunk_blobs = HashMap::new();
        let mut missing_digests = Vec::new();
        let mut queued_missing = HashSet::new();

        for digest in chunk_digests {
            if chunk_blobs.contains_key(digest) {
                continue;
            }
            if let Some(cache) = &self.local_chunk_cache {
                if let Some(blob) = cache
                    .read(
                        digest,
                        self.names
                            .digest_function_of(&digest)
                            .map(DigestFunction::to_grpc),
                    )
                    .await?
                {
                    chunk_blobs.insert(digest.clone(), blob);
                    continue;
                }
            }
            if queued_missing.insert(digest.clone()) {
                missing_digests.push(digest.clone());
            }
        }

        if missing_digests.is_empty() {
            return Ok(chunk_blobs);
        }

        let response = self
            .download_direct(
                metadata,
                DownloadRequest {
                    inlined_digests: Some(missing_digests.clone()),
                    ..Default::default()
                },
            )
            .await?;
        let remote_chunk_blobs = response.inlined_blobs.unwrap_or_default();
        anyhow::ensure!(
            remote_chunk_blobs.len() == missing_digests.len(),
            "Chunked download received {} chunks, expected {}",
            remote_chunk_blobs.len(),
            missing_digests.len()
        );

        for (expected_digest, chunk_blob) in missing_digests.into_iter().zip(remote_chunk_blobs) {
            anyhow::ensure!(
                chunk_blob.digest == expected_digest,
                "Chunked download received digest `{}`, expected `{expected_digest}`",
                chunk_blob.digest
            );
            if let Some(cache) = &self.local_chunk_cache {
                cache
                    .write(
                        &expected_digest,
                        &chunk_blob.blob,
                        self.names
                            .digest_function_of(&expected_digest)
                            .map(DigestFunction::to_grpc),
                    )
                    .await;
            }
            chunk_blobs.insert(expected_digest, chunk_blob.blob);
        }

        Ok(chunk_blobs)
    }

    async fn download_fast_cdc_chunk(
        &self,
        metadata: RemoteExecutionMetadata,
        digest: &TDigest,
    ) -> anyhow::Result<Vec<u8>> {
        if let Some(cache) = &self.local_chunk_cache {
            if let Some(blob) = cache
                .read(
                    digest,
                    self.names
                        .digest_function_of(digest)
                        .map(DigestFunction::to_grpc),
                )
                .await?
            {
                return Ok(blob);
            }
        }

        let response = self
            .download_direct(
                metadata,
                DownloadRequest {
                    inlined_digests: Some(vec![digest.clone()]),
                    ..Default::default()
                },
            )
            .await?;
        let mut remote_chunk_blobs = response.inlined_blobs.unwrap_or_default();
        anyhow::ensure!(
            remote_chunk_blobs.len() == 1,
            "Chunked download received {} chunks, expected 1",
            remote_chunk_blobs.len()
        );

        let chunk_blob = remote_chunk_blobs
            .pop()
            .context("Missing downloaded chunk")?;
        anyhow::ensure!(
            chunk_blob.digest == *digest,
            "Chunked download received digest `{}`, expected `{digest}`",
            chunk_blob.digest
        );
        if let Some(cache) = &self.local_chunk_cache {
            cache
                .write(
                    digest,
                    &chunk_blob.blob,
                    self.names
                        .digest_function_of(digest)
                        .map(DigestFunction::to_grpc),
                )
                .await;
        }

        Ok(chunk_blob.blob)
    }

    async fn download_fast_cdc_file(
        &self,
        metadata: RemoteExecutionMetadata,
        file: NamedDigestWithPermissions,
        config: &FastCdc2020Config,
    ) -> anyhow::Result<()> {
        let split = self
            .split_blob(
                metadata.clone(),
                SplitBlobRequest {
                    blob_digest: file.named_digest.digest.clone(),
                    chunking_function: config.chunking_function(),
                    ..Default::default()
                },
            )
            .await?;
        let chunk_digests = split.chunk_digests;

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            if file.is_executable {
                opts.mode(0o755);
            } else {
                opts.mode(0o644);
            }
        }

        let mut output = opts
            .open(&file.named_digest.name)
            .await
            .context("Error opening")?;
        let mut hash_validators = BlobHashValidators::new(
            &file.named_digest.digest.hash,
            self.names
                .digest_function_of(&file.named_digest.digest)
                .map(DigestFunction::to_grpc),
        )?;
        let mut copied_bytes = 0usize;

        for chunk_digest in chunk_digests {
            let chunk_blob = self
                .download_fast_cdc_chunk(metadata.clone(), &chunk_digest)
                .await?;
            copied_bytes = copied_bytes
                .checked_add(chunk_blob.len())
                .with_context(|| {
                    format!(
                        "Downloaded blob is too large to validate on this platform: {}",
                        file.named_digest.digest
                    )
                })?;
            hash_validators.update(&chunk_blob);
            output
                .write_all(chunk_blob.as_slice())
                .await
                .with_context(|| format!("Error writing chunk of: {}", file.named_digest.digest))?;
        }
        validate_downloaded_blob_size(&file.named_digest.digest, copied_bytes)?;
        hash_validators.finish(&file.named_digest.digest)?;
        output.flush().await.context("Error flushing")?;

        Ok(())
    }

    async fn download_direct(
        &self,
        metadata: RemoteExecutionMetadata,
        request: DownloadRequest,
    ) -> anyhow::Result<DownloadResponse> {
        download_impl(
            &self.runtime_opts,
            &self.names,
            request,
            self.bystream_compressor,
            self.capabilities.max_total_batch_size,
            &self.active_downloads,
            |re_request| {
                let metadata = metadata.clone();
                async move {
                    retry_grpc_request_with_client_reconnect(
                        self.grpc_clients.clone(),
                        GrpcClientKind::Cas,
                        self.runtime_opts.retries,
                        Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
                        || {
                            let grpc_clients = self.grpc_clients.clone();
                            let metadata = metadata.clone();
                            let re_request = re_request.clone();
                            async move {
                                let mut client = grpc_clients.cas_client().await?;
                                Ok(client
                                    .batch_read_blobs(with_re_metadata_timeout(
                                        re_request,
                                        metadata,
                                        self.runtime_opts.use_fbcode_metadata,
                                        self.runtime_opts.grpc_request_timeout,
                                    ))
                                    .await?
                                    .into_inner())
                            }
                        },
                    )
                    .await
                }
            },
            |read_request| {
                let metadata = metadata.clone();
                async move {
                    let response = retry_grpc_request_with_client_reconnect(
                        self.grpc_clients.clone(),
                        GrpcClientKind::ByteStream,
                        self.runtime_opts.retries,
                        Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
                        || {
                            let grpc_clients = self.grpc_clients.clone();
                            let metadata = metadata.clone();
                            let read_request = read_request.clone();
                            async move {
                                let mut client = grpc_clients.bytestream_client().await?;
                                Ok(client
                                    .read(with_re_metadata(
                                        read_request,
                                        &metadata,
                                        self.runtime_opts.use_fbcode_metadata,
                                    ))
                                    .await?
                                    .into_inner())
                            }
                        },
                    )
                    .await?;
                    Ok(Box::pin(response.into_stream()))
                }
            },
            || {
                let grpc_clients = self.grpc_clients.clone();
                async move {
                    grpc_clients
                        .reconnect_after_broken_connection(GrpcClientKind::ByteStream)
                        .await;
                }
            },
        )
        .await
    }

    pub async fn get_digests_ttl(
        &self,
        metadata: &RemoteExecutionMetadata,
        request: GetDigestsTtlRequest,
    ) -> anyhow::Result<GetDigestsTtlResponse> {
        let mut remote_results: HashMap<TDigest, DigestRemoteState> = HashMap::new();
        let mut digests_to_check: Vec<TDigest> = Vec::new();

        // A call that is only about blobs that the CAS cannot hold fails, which tells the
        // caller why. A call may also be about the blobs of unrelated actions: see below.
        if !request
            .digests
            .iter()
            .any(|digest| self.names.cas_may_hold(digest))
        {
            self.names
                .by_digest_function(&request.digests, |digest| *digest)?;
        }

        let batch_size = self.runtime_opts.find_missing_blobs_batch_size;
        let mut digest_iter = request.digests.iter();
        while digest_iter.len() > 0 {
            // Sort our blobs based on what action we need to take
            {
                let mut find_missing_cache = self.find_missing_cache.lock().unwrap();
                for digest in digest_iter.by_ref() {
                    if let Some(rs) = find_missing_cache.get(digest) {
                        // We have our final result already cached
                        remote_results.insert(digest.clone(), rs);
                    } else {
                        // We can check this blob
                        digests_to_check.push(digest.clone());
                    }
                    if digests_to_check.len() >= batch_size {
                        break;
                    }
                }
            }

            // Send a request and notify others of the result
            if !digests_to_check.is_empty() {
                // Build the set of missing digests first, so we don't
                // prematurely cache them as ExistsOnRemote.
                let mut missing: HashSet<TDigest> = HashSet::new();
                // A CAS that does not have the function of a digest does not hold its blob. It
                // is not asked: its refusal would be the answer for every digest of the call.
                let (held, not_held): (Vec<&TDigest>, Vec<&TDigest>) = digests_to_check
                    .iter()
                    .partition(|digest| self.names.cas_may_hold(digest));
                missing.extend(not_held.into_iter().cloned());
                // A request is about digests of one function.
                let by_function = self.names.by_digest_function(held, |digest| *digest)?;
                for (digest_function, digests) in by_function {
                    tracing::debug!(num_digests = digests.len(), "FindMissingBlobs");
                    let blob_digests: Vec<_> = digests.into_iter().map(tdigest_to).collect();
                    let resp: FindMissingBlobsResponse = retry_grpc_request_with_client_reconnect(
                        self.grpc_clients.clone(),
                        GrpcClientKind::Cas,
                        self.runtime_opts.retries,
                        Duration::from_millis(self.runtime_opts.retry_max_delay_ms),
                        || {
                            let grpc_clients = self.grpc_clients.clone();
                            let request = self
                                .names
                                .find_missing_blobs(digest_function, blob_digests.clone());
                            async move {
                                let mut cas_client = grpc_clients.cas_client().await?;
                                Ok(cas_client
                                    .find_missing_blobs(with_re_metadata_timeout(
                                        request,
                                        metadata.clone(),
                                        self.runtime_opts.use_fbcode_metadata,
                                        self.runtime_opts.grpc_request_timeout,
                                    ))
                                    .await?
                                    .into_inner())
                            }
                        },
                    )
                    .await
                    .context("Failed to request what blobs are not present on remote")?;
                    validate_find_missing_blobs_response_digests(&blob_digests, &resp)?;
                    missing.extend(resp.missing_blob_digests.into_iter().map(tdigest_from));
                }

                let mut find_missing_cache = self.find_missing_cache.lock().unwrap();
                for digest in &digests_to_check {
                    if missing.contains(digest) {
                        // Missing is a transient state: the blob may be uploaded
                        // or produced by an RE action at any time.  Do NOT cache
                        // it -- a stale "Missing" entry would prevent future
                        // FindMissingBlobs RPCs, and a premature "ExistsOnRemote"
                        // entry would cause concurrent actions to skip uploading
                        // a blob that hasn't been uploaded yet.
                        remote_results.insert(digest.clone(), DigestRemoteState::Missing);
                    } else {
                        remote_results.insert(digest.clone(), DigestRemoteState::ExistsOnRemote);
                        find_missing_cache.put(digest.clone(), DigestRemoteState::ExistsOnRemote);
                    }
                }
                digests_to_check.clear();
            }
        }

        Ok(GetDigestsTtlResponse {
            digests_with_ttl: remote_results
                .iter()
                .map(|(digest, rs)| match rs {
                    DigestRemoteState::Missing => DigestWithTtl {
                        digest: digest.clone(),
                        ttl: 0,
                    },
                    DigestRemoteState::ExistsOnRemote => DigestWithTtl {
                        digest: digest.clone(),
                        ttl: self.runtime_opts.cas_ttl_secs,
                    },
                })
                .collect::<Vec<DigestWithTtl>>(),
        })
    }

    pub async fn extend_digest_ttl(
        &self,
        _metadata: &RemoteExecutionMetadata,
        _request: ExtendDigestsTtlRequest,
    ) -> anyhow::Result<TDigest> {
        // TODO(arr)
        Err(anyhow::anyhow!("Not implemented (RE extend_digest_ttl)"))
    }

    pub fn get_execution_client(&self) -> &Self {
        self
    }

    pub fn get_cas_client(&self) -> &Self {
        self
    }

    pub fn get_action_cache_client(&self) -> &Self {
        self
    }

    pub fn get_metrics_client(&self) -> &Self {
        self
    }

    pub fn get_session_id(&self) -> &str {
        // TODO(aloiscochard): Return a unique ID, ideally from the GRPC client
        "GRPC-SESSION-ID"
    }

    pub fn get_experiment_name(&self) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    pub fn release_temporary_memory(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn validate_upload_digest_size(
    digest: &TDigest,
    max_cas_blob_size_bytes: Option<i64>,
) -> anyhow::Result<()> {
    let Some(max_cas_blob_size_bytes) = max_cas_blob_size_bytes else {
        return Ok(());
    };

    if digest.size_in_bytes > max_cas_blob_size_bytes {
        return Err(anyhow::anyhow!(
            "CAS blob `{digest}` is {} bytes, exceeding server max_cas_blob_size_bytes {}",
            digest.size_in_bytes,
            max_cas_blob_size_bytes
        ));
    }

    Ok(())
}

fn validate_upload_request_sizes(
    request: &UploadRequest,
    max_cas_blob_size_bytes: Option<i64>,
) -> anyhow::Result<()> {
    for blob in request.inlined_blobs_with_digest.iter().flatten() {
        validate_upload_digest_size(&blob.digest, max_cas_blob_size_bytes)
            .context("Upload request contains an oversized inlined blob")?;
    }

    for file in request.files_with_digest.iter().flatten() {
        validate_upload_digest_size(&file.digest, max_cas_blob_size_bytes)
            .with_context(|| format!("Upload request contains oversized file `{}`", file.name))?;
    }

    for directory in request.directories.iter().flatten() {
        if let Some(digest) = &directory.digest {
            validate_upload_digest_size(digest, max_cas_blob_size_bytes).with_context(|| {
                format!(
                    "Upload request contains oversized directory `{}`",
                    directory.path
                )
            })?;
        }
    }

    Ok(())
}

fn upload_payload_digests(request: &UploadRequest) -> Vec<TDigest> {
    let mut digests = Vec::new();

    if let Some(blobs) = &request.inlined_blobs_with_digest {
        digests.extend(blobs.iter().map(|blob| blob.digest.clone()));
    }
    if let Some(files) = &request.files_with_digest {
        digests.extend(files.iter().map(|file| file.digest.clone()));
    }

    digests
}

fn digest_name(digest: &Digest) -> String {
    format!("{}/{}", digest.hash, digest.size_bytes)
}

fn validate_find_missing_blobs_response_digests(
    requested_digests: &[Digest],
    response: &FindMissingBlobsResponse,
) -> anyhow::Result<()> {
    let mut unmatched_digests = requested_digests.to_vec();
    let mut failures = Vec::new();

    for digest in &response.missing_blob_digests {
        let Some(index) = unmatched_digests
            .iter()
            .position(|requested| requested == digest)
        else {
            failures.push(format!(
                "FindMissingBlobs response included unexpected digest `{}`",
                digest_name(digest)
            ));
            continue;
        };
        unmatched_digests.swap_remove(index);
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("FindMissingBlobs failed: {:?}", failures))
    }
}

fn validate_batch_read_blobs_response_digests(
    requested_digests: &[Digest],
    response: &BatchReadBlobsResponse,
) -> anyhow::Result<()> {
    let mut missing_digests = requested_digests.to_vec();
    let mut failures = Vec::new();

    for response in &response.responses {
        let Some(digest) = &response.digest else {
            failures.push("BatchReadBlobs response omitted a digest".to_owned());
            continue;
        };

        let Some(index) = missing_digests
            .iter()
            .position(|requested| requested == digest)
        else {
            failures.push(format!(
                "BatchReadBlobs response included unexpected digest `{}`",
                digest_name(digest)
            ));
            continue;
        };
        missing_digests.swap_remove(index);
    }

    for digest in &missing_digests {
        failures.push(format!(
            "BatchReadBlobs response missing digest `{}`",
            digest_name(digest)
        ));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("Batch download failed: {:?}", failures))
    }
}

fn validate_batch_update_blobs_response(
    requested_digests: &[Digest],
    response: &BatchUpdateBlobsResponse,
) -> anyhow::Result<()> {
    let mut missing_digests = requested_digests.to_vec();
    let mut failures = Vec::new();

    for response in &response.responses {
        let Some(digest) = &response.digest else {
            failures.push("BatchUpdateBlobs response omitted a digest".to_owned());
            continue;
        };

        let Some(index) = missing_digests
            .iter()
            .position(|requested| requested == digest)
        else {
            failures.push(format!(
                "BatchUpdateBlobs response included unexpected digest `{}`",
                digest_name(digest)
            ));
            continue;
        };
        missing_digests.swap_remove(index);

        let status = response.status.as_ref().cloned().unwrap_or_default();
        if status.code != Code::Ok as i32 {
            failures.push(format!(
                "Unable to upload blob '{}', rpc status code: {}, message: \"{}\"",
                digest_name(digest),
                status.code,
                status.message
            ));
        }
    }

    for digest in &missing_digests {
        failures.push(format!(
            "BatchUpdateBlobs response missing digest `{}`",
            digest_name(digest)
        ));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("Batch upload failed: {:?}", failures))
    }
}

fn convert_action_result(
    action_result: ActionResult,
    cas_ttl_secs: i64,
) -> anyhow::Result<TActionResult2> {
    let execution_metadata = action_result
        .execution_metadata
        .with_context(|| "The execution metadata are not defined.")?;

    let output_files = action_result
        .output_files
        .into_iter()
        .map(|output_file| {
            let output_file_digest = output_file.digest.with_context(|| "Digest not found.")?;

            anyhow::Ok(TFile {
                digest: DigestWithStatus {
                    status: tstatus_ok(),
                    digest: tdigest_from(output_file_digest),
                    _dot_dot_default: (),
                },
                name: output_file.path,
                existed: false,
                executable: output_file.is_executable,
                ttl: cas_ttl_secs,
                _dot_dot_default: (),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let output_symlinks = action_result
        .output_symlinks
        .into_iter()
        .map(|output_symlink| {
            anyhow::Ok(TSymlink {
                name: output_symlink.path,
                target: output_symlink.target,
                _dot_dot_default: (),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let output_directories = action_result
        .output_directories
        .into_iter()
        .map(|output_directory| {
            let digest = tdigest_from(
                output_directory
                    .tree_digest
                    .with_context(|| "Tree digest not defined.")?,
            );
            anyhow::Ok(TDirectory2 {
                path: output_directory.path,
                tree_digest: digest.clone(),
                root_directory_digest: digest,
                _dot_dot_default: (),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let action_result = TActionResult2 {
        output_files,
        output_symlinks,
        output_directories,
        exit_code: action_result.exit_code,
        stdout_raw: Some(action_result.stdout_raw),
        stdout_digest: action_result.stdout_digest.map(tdigest_from),
        stderr_raw: Some(action_result.stderr_raw),
        stderr_digest: action_result.stderr_digest.map(tdigest_from),

        execution_metadata: Box::new(TExecutedActionMetadata {
            worker: execution_metadata.worker,
            queued_timestamp: ttimestamp_from(execution_metadata.queued_timestamp),
            worker_start_timestamp: ttimestamp_from(execution_metadata.worker_start_timestamp),
            worker_completed_timestamp: ttimestamp_from(
                execution_metadata.worker_completed_timestamp,
            ),
            input_fetch_start_timestamp: ttimestamp_from(
                execution_metadata.input_fetch_start_timestamp,
            ),
            input_fetch_completed_timestamp: ttimestamp_from(
                execution_metadata.input_fetch_completed_timestamp,
            ),
            execution_start_timestamp: ttimestamp_from(
                execution_metadata.execution_start_timestamp,
            ),
            execution_completed_timestamp: ttimestamp_from(
                execution_metadata.execution_completed_timestamp,
            ),
            output_upload_start_timestamp: ttimestamp_from(
                execution_metadata.output_upload_start_timestamp,
            ),
            output_upload_completed_timestamp: ttimestamp_from(
                execution_metadata.output_upload_completed_timestamp,
            ),
            auxiliary_metadata: execution_metadata
                .auxiliary_metadata
                .into_iter()
                .map(tany_from)
                .collect::<Vec<_>>(),
            input_analyzing_start_timestamp: Default::default(),
            input_analyzing_completed_timestamp: Default::default(),
            execution_dir: "".to_owned(),
            execution_attempts: 0,
            last_queued_timestamp: Default::default(),
            ..Default::default()
        }),
        ..Default::default()
    };

    Ok(action_result)
}

fn convert_t_action_result2(t_action_result: &TActionResult2) -> anyhow::Result<ActionResult> {
    let t_execution_metadata = &t_action_result.execution_metadata;
    let virtual_execution_duration = prost_types::Duration::try_from(
        t_execution_metadata
            .execution_completed_timestamp
            .saturating_duration_since(&t_execution_metadata.execution_start_timestamp),
    )?;
    let execution_metadata = Some(ExecutedActionMetadata {
        worker: t_execution_metadata.worker.clone(),
        queued_timestamp: Some(ttimestamp_to(&t_execution_metadata.queued_timestamp)),
        worker_start_timestamp: Some(ttimestamp_to(&t_execution_metadata.worker_start_timestamp)),
        worker_completed_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.worker_completed_timestamp,
        )),
        input_fetch_start_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.input_fetch_start_timestamp,
        )),
        input_fetch_completed_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.input_fetch_completed_timestamp,
        )),
        execution_start_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.execution_start_timestamp,
        )),
        execution_completed_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.execution_completed_timestamp,
        )),
        virtual_execution_duration: Some(virtual_execution_duration),
        output_upload_start_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.output_upload_start_timestamp,
        )),
        output_upload_completed_timestamp: Some(ttimestamp_to(
            &t_execution_metadata.output_upload_completed_timestamp,
        )),
        auxiliary_metadata: t_execution_metadata
            .auxiliary_metadata
            .iter()
            .map(tany_to)
            .collect::<Vec<_>>(),
    });

    let output_files = t_action_result
        .output_files
        .iter()
        .map(|output_file| OutputFile {
            path: output_file.name.clone(),
            digest: Some(tdigest_to(&output_file.digest.digest)),
            is_executable: output_file.executable,
            contents: Vec::new(),
            node_properties: None,
        })
        .collect::<Vec<_>>();

    let output_symlinks = t_action_result
        .output_symlinks
        .iter()
        .map(|output_symlink| OutputSymlink {
            path: output_symlink.name.clone(),
            target: output_symlink.target.clone(),
            node_properties: None,
        })
        .collect::<Vec<_>>();

    let output_directories = t_action_result
        .output_directories
        .iter()
        .map(|output_directory| {
            let digest = tdigest_to(&output_directory.tree_digest);
            OutputDirectory {
                path: output_directory.path.clone(),
                tree_digest: Some(digest.clone()),
                is_topologically_sorted: false,
                root_directory_digest: None,
            }
        })
        .collect::<Vec<_>>();

    let action_result = ActionResult {
        output_files,
        output_symlinks,
        output_directories,
        exit_code: t_action_result.exit_code,
        stdout_raw: Vec::new(),
        stdout_digest: t_action_result.stdout_digest.as_ref().map(tdigest_to),
        stderr_raw: Vec::new(),
        stderr_digest: t_action_result.stderr_digest.as_ref().map(tdigest_to),
        execution_metadata,
        ..Default::default()
    };

    Ok(action_result)
}

async fn read_with_progress_timeout(
    reader: &mut Pin<Box<dyn AsyncRead + Unpin + Send>>,
    buffer: &mut [u8],
    timeout: Duration,
) -> anyhow::Result<usize> {
    match tokio::time::timeout(timeout, reader.read(buffer)).await {
        Ok(result) => result.map_err(anyhow::Error::from),
        Err(_) => Err(REClientError {
            code: TCode::DEADLINE_EXCEEDED,
            message: format!(
                "ByteStream read made no progress for {}s",
                timeout.as_secs()
            ),
            group: TCodeReasonGroup::RE_CONNECTION,
        }
        .into()),
    }
}

async fn download_impl<Byt, BytRet, Cas, RetryFut>(
    opts: &RERuntimeOpts,
    names: &BlobNames,
    request: DownloadRequest,
    bystream_compressor: Option<Compressor>,
    max_total_batch_size: usize,
    active_downloads: &ActiveTransferRegistry<ActiveDownloadResult>,
    cas_f: impl Fn(BatchReadBlobsRequest) -> Cas,
    bystream_fut: impl Fn(ReadRequest) -> Byt + Sync + Send + Copy,
    bystream_retry_hook: impl Fn() -> RetryFut + Copy,
) -> anyhow::Result<DownloadResponse>
where
    Byt: Future<Output = anyhow::Result<Pin<Box<BytRet>>>>,
    BytRet: Stream<Item = Result<ReadResponse, tonic::Status>> + Send + 'static,
    Cas: Future<Output = anyhow::Result<BatchReadBlobsResponse>>,
    RetryFut: Future<Output = ()>,
{
    let hash_function = |digest: &TDigest| {
        names
            .digest_function_of(digest)
            .map(DigestFunction::to_grpc)
    };
    let retries = opts.retries;
    let retry_max_delay = Duration::from_millis(opts.retry_max_delay_ms);
    let bystream_progress_timeout = opts.bytestream_progress_timeout;
    let remote_cache_compression_threshold = opts.remote_cache_compression_threshold;

    let bystream_reader = |digest: TDigest, read_offset: i64| async move {
        let compressor = compression_for_blob(
            bystream_compressor,
            digest.size_in_bytes,
            remote_cache_compression_threshold,
        );
        let resource_name = names.read_resource(compressor, &digest)?;

        bystream_fut(ReadRequest {
            resource_name: resource_name.clone(),
            read_offset,
            read_limit: 0,
        })
        .await
        // adapt the tokio Stream of ReadResponse into a StreamReader
        .map(|p| {
            let blob_reader = StreamReader::new(
                p.map(|r| r.map(|rr| Cursor::new(rr.data)).map_err(io::Error::other)),
            );
            // Wrap the blob reader in a compression reader
            let reader: Pin<Box<dyn AsyncRead + Unpin + Send>> = match compressor {
                None => Pin::new(Box::new(blob_reader)),
                Some(Compressor::Zstd) => {
                    let mut decoder = ZstdDecoder::new(blob_reader);
                    decoder.multiple_members(true);
                    Pin::new(Box::new(decoder))
                }
                Some(Compressor::Deflate) => {
                    let mut decoder = DeflateDecoder::new(blob_reader);
                    decoder.multiple_members(true);
                    Pin::new(Box::new(decoder))
                }
                Some(Compressor::Brotli) => {
                    let mut decoder = BrotliDecoder::new(blob_reader);
                    decoder.multiple_members(true);
                    Pin::new(Box::new(decoder))
                }
            };

            reader
        })
        .with_context(|| format!("Failed to read {resource_name} from Bytestream service"))
    };

    let inlined_digests = request.inlined_digests.unwrap_or_default();
    let file_digests = request.file_digests.unwrap_or_default();

    // Advertise zstd for BatchReadBlobs responses when the server supports it; Identity is always
    // acceptable as a fallback and the server decides per-blob what to actually return.
    let acceptable_compressors = if opts.batch_read_zstd {
        vec![
            compressor::Value::Zstd as i32,
            compressor::Value::Identity as i32,
        ]
    } else {
        vec![compressor::Value::Identity as i32]
    };

    let mut requests = vec![];
    let digests = file_digests
        .iter()
        .map(|req| &req.named_digest.digest)
        .chain(inlined_digests.iter())
        .filter(|d| d.size_in_bytes > 0);
    // A request is about digests of one function.
    for (digest_function, digests) in names.by_digest_function(digests, |digest| *digest)? {
        let mut curr_size = 0;
        let mut curr_digests = vec![];
        for digest in digests.into_iter().map(tdigest_to) {
            if digest.size_bytes as usize > max_total_batch_size {
                // digest is too big to download in a BatchReadBlobsRequest
                // need to use the bytstream api
                continue;
            }
            let would_exceed = curr_size + digest.size_bytes > max_total_batch_size as i64;
            if !curr_digests.is_empty() && would_exceed {
                requests.push(names.batch_read_blobs(
                    digest_function,
                    std::mem::take(&mut curr_digests),
                    acceptable_compressors.clone(),
                ));
                curr_size = digest.size_bytes;
            } else {
                curr_size += digest.size_bytes;
            }
            curr_digests.push(digest.clone());
        }

        if !curr_digests.is_empty() {
            requests.push(names.batch_read_blobs(
                digest_function,
                curr_digests,
                acceptable_compressors.clone(),
            ));
        }
    }

    let mut batched_blobs_response = HashMap::new();
    for read_blob_req in requests {
        let requested_digests = read_blob_req.digests.clone();
        let resp = cas_f(read_blob_req)
            .await
            .context("Failed to make BatchReadBlobs request")?;
        validate_batch_read_blobs_response_digests(&requested_digests, &resp)?;
        for r in resp.responses.into_iter() {
            let digest = tdigest_from(r.digest.context("Response digest not found.")?);
            check_status(r.status.unwrap_or_default())?;
            let data = if r.compressor == compressor::Value::Identity as i32 {
                r.data
            } else if r.compressor == compressor::Value::Zstd as i32 {
                zstd_decompress_blob(&r.data)
                    .await
                    .context("Failed to decompress zstd BatchReadBlobs response")?
            } else {
                return Err(anyhow::anyhow!(
                    "BatchReadBlobs response for `{}` used an unsupported compressor: {}",
                    digest,
                    r.compressor
                ));
            };
            batched_blobs_response.insert(digest, data);
        }
    }

    let get = |digest: &TDigest| -> anyhow::Result<Vec<u8>> {
        if digest.size_in_bytes == 0 {
            validate_downloaded_blob(digest, &[], hash_function(digest))?;
            return Ok(Vec::new());
        }

        let data = batched_blobs_response
            .get(digest)
            .with_context(|| format!("Did not receive digest data for `{digest}`"))?
            .clone();
        validate_downloaded_blob(digest, &data, hash_function(digest))?;
        Ok(data)
    };

    let mut inlined_blobs = vec![];
    for digest in inlined_digests {
        let data = if digest.size_in_bytes as usize > max_total_batch_size {
            match active_downloads.enter(digest.clone()) {
                ActiveTransfer::Follower(state) => {
                    let result = ActiveTransferRegistry::wait(state).await?;
                    let data = active_download_result_to_bytes(&result).await?;
                    validate_downloaded_blob(&digest, &data, hash_function(&digest))?;
                    data
                }
                ActiveTransfer::Leader(leader) => {
                    let result = async {
                        let mut accum = vec![];
                        let restart_from_zero = compression_for_blob(
                            bystream_compressor,
                            digest.size_in_bytes,
                            remote_cache_compression_threshold,
                        )
                        .is_some();
                        let mut retry_attempt = 0usize;
                        let mut next_delay = Duration::from_millis(GRPC_RETRY_INITIAL_DELAY_MILLIS);
                        let data = loop {
                            if restart_from_zero {
                                accum.clear();
                            }
                            let read_offset = if restart_from_zero {
                                0
                            } else {
                                i64::try_from(accum.len()).with_context(|| {
                        format!("Downloaded blob is too large to resume on this platform: {digest}")
                    })?
                            };

                            let read_result: anyhow::Result<()> = async {
                                let mut reader =
                                    bystream_reader(digest.clone(), read_offset).await?;
                                let mut buffer = vec![0u8; 64 * 1024];
                                loop {
                                    let read_bytes = read_with_progress_timeout(
                                        &mut reader,
                                        &mut buffer,
                                        bystream_progress_timeout,
                                    )
                                    .await
                                    .with_context(|| format!("Error reading chunk of: {digest}"))?;
                                    if read_bytes == 0 {
                                        break;
                                    }
                                    accum.extend_from_slice(&buffer[..read_bytes]);
                                }
                                anyhow::Ok(())
                            }
                            .await;

                            match read_result {
                                Ok(()) => {
                                    validate_downloaded_blob(
                                        &digest,
                                        &accum,
                                        hash_function(&digest),
                                    )?;
                                    break accum;
                                }
                                Err(err)
                                    if retry_attempt < retries && is_retryable_grpc_error(&err) =>
                                {
                                    if is_broken_connection_error(&err) {
                                        bystream_retry_hook().await;
                                    }
                                    let delay = grpc_error_retry_delay(&err)
                                        .map(|delay| std::cmp::min(delay, retry_max_delay))
                                        .unwrap_or_else(|| jittered_retry_delay(next_delay));
                                    tracing::debug!(
                                        digest = %digest,
                                        retry_attempt = retry_attempt + 1,
                                        retries,
                                        read_offset,
                                        delay_ms = delay.as_millis(),
                                        "Retrying ByteStream read"
                                    );
                                    tokio::time::sleep(delay).await;
                                    retry_attempt += 1;
                                    next_delay = std::cmp::min(
                                        next_delay.saturating_mul(2),
                                        retry_max_delay,
                                    );
                                }
                                Err(err) => {
                                    return Err(normalize_re_error(err)
                                        .context(format!("Error downloading digest `{digest}`")));
                                }
                            }
                        };
                        anyhow::Ok(data)
                    }
                    .await;
                    let result = leader.finish(result.map(ActiveDownloadResult::Bytes))?;
                    active_download_result_into_bytes(result).await?
                }
            }
        } else {
            get(&digest)?
        };
        inlined_blobs.push(InlinedDigestWithStatus {
            digest,
            status: tstatus_ok(),
            blob: data,
        })
    }

    let writes = file_digests.iter().map(|req| async {
        let fut = async {
            // If the data is small enough to be transferred in a batch
            // blob update, write it all at once to the file. Otherwise, it'll
            // be streamed in chunks as the remote responds.
            if req.named_digest.digest.size_in_bytes <= max_total_batch_size as i64 {
                let data = get(&req.named_digest.digest)?;
                write_active_download_result_to_file(
                    &ActiveDownloadResult::Bytes(data),
                    &req.named_digest.name,
                    req.is_executable,
                )
                .await?;
                return anyhow::Ok(());
            }
            match active_downloads.enter(req.named_digest.digest.clone()) {
                ActiveTransfer::Follower(state) => {
                    let result = ActiveTransferRegistry::wait(state).await?;
                    write_active_download_result_to_file(
                        &result,
                        &req.named_digest.name,
                        req.is_executable,
                    )
                    .await?;
                }
                ActiveTransfer::Leader(leader) => {
                    let result = async {
                        let mut file = download_output_options(req.is_executable)
                            .open(&req.named_digest.name)
                            .await
                            .context("Error opening")?;
                let restart_from_zero = compression_for_blob(
                    bystream_compressor,
                    req.named_digest.digest.size_in_bytes,
                    remote_cache_compression_threshold,
                )
                .is_some();
                let mut hash_validators = BlobHashValidators::new(
                    &req.named_digest.digest.hash,
                    hash_function(&req.named_digest.digest),
                )?;
                let mut copied_bytes = 0usize;
                let mut retry_attempt = 0usize;
                let mut next_delay = Duration::from_millis(GRPC_RETRY_INITIAL_DELAY_MILLIS);
                loop {
                    if restart_from_zero {
                        copied_bytes = 0;
                        hash_validators = BlobHashValidators::new(
                            &req.named_digest.digest.hash,
                            hash_function(&req.named_digest.digest),
                        )?;
                        file.set_len(0).await.with_context(|| {
                            format!("Error truncating: {}", req.named_digest.digest)
                        })?;
                        file.seek(SeekFrom::Start(0)).await.with_context(|| {
                            format!("Error seeking: {}", req.named_digest.digest)
                        })?;
                    }

                    let read_offset = if restart_from_zero {
                        0
                    } else {
                        i64::try_from(copied_bytes).with_context(|| {
                            format!(
                                "Downloaded blob is too large to resume on this platform: {}",
                                req.named_digest.digest
                            )
                        })?
                    };

                    let read_result: anyhow::Result<()> = async {
                        let mut reader =
                            bystream_reader(req.named_digest.digest.clone(), read_offset).await?;
                        let mut buffer = vec![0u8; 64 * 1024];
                        loop {
                            let read_bytes = read_with_progress_timeout(
                                &mut reader,
                                &mut buffer,
                                bystream_progress_timeout,
                            )
                            .await
                            .with_context(|| {
                                format!("Error reading chunk of: {}", req.named_digest.digest)
                            })?;
                            if read_bytes == 0 {
                                break;
                            }
                            copied_bytes = copied_bytes.checked_add(read_bytes).with_context(
                                || {
                                    format!(
                                        "Downloaded blob is too large to validate on this platform: {}",
                                        req.named_digest.digest
                                    )
                                },
                            )?;
                            hash_validators.update(&buffer[..read_bytes]);
                            file.write_all(&buffer[..read_bytes])
                                .await
                                .with_context(|| {
                                    format!("Error writing chunk of: {}", req.named_digest.digest)
                                })?;
                        }
                        anyhow::Ok(())
                    }
                    .await;

                    match read_result {
                        Ok(()) => break,
                    Err(err) if retry_attempt < retries && is_retryable_grpc_error(&err) => {
                        if is_broken_connection_error(&err) {
                            bystream_retry_hook().await;
                        }
                        let delay = grpc_error_retry_delay(&err)
                            .map(|delay| std::cmp::min(delay, retry_max_delay))
                            .unwrap_or_else(|| jittered_retry_delay(next_delay));
                        tracing::debug!(
                            digest = %req.named_digest.digest,
                            retry_attempt = retry_attempt + 1,
                            retries,
                            read_offset,
                            delay_ms = delay.as_millis(),
                            "Retrying ByteStream file download"
                        );
                        tokio::time::sleep(delay).await;
                        retry_attempt += 1;
                        next_delay = std::cmp::min(next_delay.saturating_mul(2), retry_max_delay);
                    }
                        Err(err) => {
                            return Err(normalize_re_error(err));
                        }
                    }
                }
                validate_downloaded_blob_size(&req.named_digest.digest, copied_bytes)?;
                hash_validators.finish(&req.named_digest.digest)?;
                        file.flush().await.context("Error flushing")?;
                        anyhow::Ok(ActiveDownloadResult::File(PathBuf::from(
                            req.named_digest.name.clone(),
                        )))
                    }
                    .await;
                    leader.finish(result)?;
                }
            }
            anyhow::Ok(())
        };
        fut.await.with_context(|| {
            format!(
                "Error downloading digest `{}` to `{}`",
                req.named_digest.digest, req.named_digest.name,
            )
        })
    });

    buck2_util::future::try_join_all(writes).await?;

    Ok(DownloadResponse {
        inlined_blobs: Some(inlined_blobs),
        directories: None,
        local_cache_stats: Default::default(),
    })
}

/// Checks the size and hash of an uncompressed ByteStream upload while it is read.
struct UploadValidator {
    digest: TDigest,
    hash_validators: Option<BlobHashValidators>,
    size: usize,
}

impl UploadValidator {
    fn new(digest: TDigest, hash_function: Option<digest_function::Value>) -> anyhow::Result<Self> {
        let hash_validators = if should_validate_upload_hash(&digest) {
            Some(BlobHashValidators::new(&digest.hash, hash_function)?)
        } else {
            None
        };
        Ok(Self {
            digest,
            hash_validators,
            size: 0,
        })
    }

    fn update(&mut self, data: &[u8]) {
        self.size += data.len();
        if let Some(hash_validators) = &mut self.hash_validators {
            hash_validators.update(data);
        }
    }

    fn finish(self) -> anyhow::Result<()> {
        validate_downloaded_blob_size(&self.digest, self.size)?;
        if let Some(hash_validators) = self.hash_validators {
            hash_validators.finish(&self.digest)?;
        }
        Ok(())
    }
}

async fn read_segment(
    reader: &mut (impl AsyncRead + Unpin),
    max_len: usize,
) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(max_len);
    reader.take(max_len as u64).read_to_end(&mut buf).await?;
    Ok(buf)
}

async fn bytestream_write<Byt>(
    resource_name: String,
    size_in_bytes: i64,
    mut reader: Pin<Box<dyn AsyncRead + Unpin + Send>>,
    max_total_batch_size: usize,
    mut validator: Option<UploadValidator>,
    bystream_fut: impl Fn(ReceiverStream<WriteRequest>) -> Byt,
) -> anyhow::Result<()>
where
    Byt: Future<Output = anyhow::Result<WriteResponse>>,
{
    let mut data = read_segment(&mut reader, max_total_batch_size).await?;
    if let Some(validator) = &mut validator {
        validator.update(&data);
    }
    if data.is_empty() {
        // As an optimization, we can silently skip uploading empty blobs
        return Ok(());
    }

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let send = {
        let resource_name = &resource_name;
        async move {
            let mut write_offset = 0;
            loop {
                // Read one segment ahead so that finish_write is set on the last data segment.
                let next = read_segment(&mut reader, max_total_batch_size).await?;
                let finish_write = next.is_empty();
                if let Some(validator) = &mut validator {
                    validator.update(&next);
                }
                if finish_write && let Some(validator) = validator.take() {
                    // End the stream without finish_write, so the server doesn't commit the
                    // blob under a digest it doesn't have.
                    validator.finish().map_err(io::Error::other)?;
                }
                let len = data.len() as i64;
                let request = WriteRequest {
                    resource_name: resource_name.clone(),
                    write_offset,
                    finish_write,
                    data,
                };
                write_offset += len;
                if tx.send(request).await.is_err() || finish_write {
                    return io::Result::Ok(write_offset);
                }
                data = next;
            }
        }
    };
    let rpc = bystream_fut(ReceiverStream::new(rx));
    tokio::pin!(send, rpc);
    let (response, bytes_sent) = tokio::select! {
        biased;
        response = &mut rpc => (response?, None),
        sent = &mut send => {
            let sent = sent?;
            (rpc.await?, Some(sent))
        }
    };
    // A server that already has the blob answers early with the full size.
    if Some(response.committed_size) != bytes_sent
        && response.committed_size != size_in_bytes
        && response.committed_size != -1
    {
        return Err(anyhow::anyhow!(
            "Failed to upload `{resource_name}`: invalid committed_size from WriteResponse"
        ));
    }

    Ok(())
}

async fn send_batch_update_blobs<Cas>(
    request: BatchUpdateBlobsRequest,
    cas_f: impl Fn(BatchUpdateBlobsRequest) -> Cas + Sync + Send + Copy,
) -> anyhow::Result<Vec<String>>
where
    Cas: Future<Output = anyhow::Result<BatchUpdateBlobsResponse>> + Send,
{
    if request.requests.is_empty() {
        return Ok(Vec::new());
    }

    let blob_hashes = request
        .requests
        .iter()
        .map(|x| x.digest.as_ref().unwrap().hash.clone())
        .collect::<Vec<String>>();
    let requested_digests = request
        .requests
        .iter()
        .map(|x| x.digest.as_ref().unwrap().clone())
        .collect::<Vec<_>>();

    let response = cas_f(request).await?;
    validate_batch_update_blobs_response(&requested_digests, &response)?;
    Ok(blob_hashes)
}

async fn upload_impl<Byt, Cas>(
    names: &BlobNames,
    request: UploadRequest,
    bystream_compressor: Option<Compressor>,
    batch_update_compressor: Option<Compressor>,
    max_total_batch_size: usize,
    remote_cache_compression_threshold: usize,
    max_concurrent_uploads: Option<usize>,
    active_uploads: &ActiveTransferRegistry<()>,
    cas_f: impl Fn(BatchUpdateBlobsRequest) -> Cas + Sync + Send + Copy,
    bystream_fut: impl Fn(ReceiverStream<WriteRequest>) -> Byt + Sync + Send + Copy,
) -> anyhow::Result<UploadResponse>
where
    Cas: Future<Output = anyhow::Result<BatchUpdateBlobsResponse>> + Send,
    Byt: Future<Output = anyhow::Result<WriteResponse>> + Send,
{
    // NOTE if we stop recording blob_hashes, we can drop out a lot of allocations.
    let mut upload_futures: Vec<BoxFuture<anyhow::Result<Vec<String>>>> = vec![];

    // For small file uploads the client should group them together and call `BatchUpdateBlobs`
    // https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto#L205
    let mut batched_blob_updates = vec![];

    // Adapt the given bystream_fut to take in an AsyncBufRead and the blob size
    let bystream_fut = |resource_name: String,
                        size_in_bytes: i64,
                        reader: Box<dyn AsyncBufRead + Unpin + Send>,
                        expected_digest: TDigest,
                        blob_compressor: Option<Compressor>| async move {
        let validator = if blob_compressor.is_none() {
            let hash_function = names
                .digest_function_of(&expected_digest)
                .map(DigestFunction::to_grpc);
            Some(UploadValidator::new(expected_digest, hash_function)?)
        } else {
            None
        };
        let reader: Pin<Box<dyn AsyncRead + Unpin + Send>> = match blob_compressor {
            None => Pin::new(Box::new(reader)),
            Some(Compressor::Zstd) => Pin::new(Box::new(ZstdEncoder::new(reader))),
            Some(Compressor::Deflate) => Pin::new(Box::new(DeflateEncoder::new(reader))),
            Some(Compressor::Brotli) => Pin::new(Box::new(BrotliEncoder::new(reader))),
        };
        bytestream_write(
            resource_name,
            size_in_bytes,
            reader,
            max_total_batch_size,
            validator,
            bystream_fut,
        )
        .await
    };

    // Create futures for any blobs that need uploading.
    for blob in request.inlined_blobs_with_digest.unwrap_or_default() {
        let hash = blob.digest.hash.clone();
        let size = blob.digest.size_in_bytes;

        // An empty blob is not uploaded, whichever function its digest is of.
        if size == 0 {
            continue;
        }
        if size <= max_total_batch_size as i64 {
            batched_blob_updates.push(BatchUploadRequest::Blob(blob));
            continue;
        }

        let blob_compressor = compression_for_blob(
            bystream_compressor,
            size,
            remote_cache_compression_threshold,
        );
        let resource_name = names.write_resource(blob_compressor, &blob.digest)?;
        let data = prost::bytes::Bytes::from(blob.blob);
        let digest = blob.digest;
        let active_upload = active_uploads.enter(digest.clone());
        let fut = async move {
            match active_upload {
                ActiveTransfer::Leader(leader) => {
                    let result = retry(|| async {
                        bystream_fut(
                            resource_name.clone(),
                            size,
                            Box::new(Cursor::new(data.clone())),
                            digest.clone(),
                            blob_compressor,
                        )
                        .await?;
                        Ok(())
                    })
                    .await;
                    leader.finish(result)?;
                }
                ActiveTransfer::Follower(state) => {
                    if blob_compressor.is_none() {
                        validate_upload_blob(
                            &digest,
                            &data,
                            names
                                .digest_function_of(&digest)
                                .map(DigestFunction::to_grpc),
                        )?;
                    }
                    ActiveTransferRegistry::wait(state).await?;
                }
            }
            Ok(vec![hash])
        };
        upload_futures.push(Box::pin(fut));
    }

    // Create futures for any files that needs uploading.
    for file in request.files_with_digest.unwrap_or_default() {
        let hash = file.digest.hash.clone();
        let size = file.digest.size_in_bytes;
        let name = file.name.clone();
        if size == 0 {
            continue;
        }
        let file_digest = file.digest.clone();
        if size <= max_total_batch_size as i64 {
            batched_blob_updates.push(BatchUploadRequest::File(file));
            continue;
        }
        let blob_compressor = compression_for_blob(
            bystream_compressor,
            size,
            remote_cache_compression_threshold,
        );
        let resource_name = names.write_resource(blob_compressor, &file.digest)?;
        let active_upload = active_uploads.enter(file_digest.clone());

        let fut = async move {
            match active_upload {
                ActiveTransfer::Leader(leader) => {
                    let result = retry(|| async {
                        let file = tokio::fs::File::open(&name)
                            .await
                            .with_context(|| format!("Opening `{name}` for reading failed"))?;

                        bystream_fut(
                            resource_name.clone(),
                            size,
                            Box::new(BufReader::new(file)),
                            file_digest.clone(),
                            blob_compressor,
                        )
                        .await
                    })
                    .await
                    .map(|_| ());
                    leader.finish(result)?;
                }
                ActiveTransfer::Follower(state) => {
                    tokio::fs::metadata(&name)
                        .await
                        .with_context(|| format!("Opening `{name}` for reading failed"))?;
                    ActiveTransferRegistry::wait(state).await?;
                }
            }
            Ok(vec![hash])
        };
        upload_futures.push(Box::pin(fut));
    }

    // Create futures for any files small enough that they
    // should be uploaded in batches.
    // A request is about digests of one function.
    let batches = names
        .by_digest_function(batched_blob_updates, BatchUploadRequest::digest)?
        .into_iter()
        .flat_map(|(digest_function, blobs)| {
            let mut batches = BatchUploadReqAggregator::new(max_total_batch_size);
            for blob in blobs {
                batches.push(blob);
            }
            batches
                .done()
                .into_iter()
                .map(move |batch| (digest_function, batch))
        });
    for (digest_function, batch) in batches {
        let fut = async move {
            let new_request = || names.batch_update_blobs(digest_function, vec![]);
            let mut re_request = new_request();
            let mut request_size = 0usize;
            let mut blob_hashes = Vec::new();
            for blob in batch {
                let (digest, data) = match blob {
                    BatchUploadRequest::Blob(blob) => {
                        let digest = blob.digest;
                        let data = blob.blob;
                        validate_upload_blob(
                            &digest,
                            &data,
                            names
                                .digest_function_of(&digest)
                                .map(DigestFunction::to_grpc),
                        )?;
                        (digest, data)
                    }
                    BatchUploadRequest::File(file) => {
                        // These should be small files, so no need to use a buffered reader.
                        let mut fin = tokio::fs::File::open(&file.name)
                            .await
                            .with_context(|| format!("Opening {} for reading failed", file.name))?;
                        let mut data = vec![];
                        fin.read_to_end(&mut data).await?;
                        validate_upload_blob(
                            &file.digest,
                            &data,
                            names
                                .digest_function_of(&file.digest)
                                .map(DigestFunction::to_grpc),
                        )?;
                        (file.digest, data)
                    }
                };
                let blob_compressor = compression_for_blob(
                    batch_update_compressor,
                    digest.size_in_bytes,
                    remote_cache_compression_threshold,
                );
                let data = if let Some(compressor) = blob_compressor {
                    compress_data(data, compressor).await.with_context(|| {
                        format!("Failed to compress BatchUpdateBlobs request for `{digest}`")
                    })?
                } else {
                    data
                };
                let additional_size = data.len();
                if !re_request.requests.is_empty()
                    && request_size + additional_size > max_total_batch_size
                {
                    blob_hashes.extend(send_batch_update_blobs(re_request, cas_f).await?);
                    re_request = new_request();
                    request_size = 0;
                }
                re_request.requests.push(Request {
                    digest: Some(tdigest_to(&digest)),
                    data,
                    compressor: blob_compressor
                        .map(|compressor| compressor.as_grpc())
                        .unwrap_or(compressor::Value::Identity as i32),
                });
                request_size += additional_size;
            }
            blob_hashes.extend(send_batch_update_blobs(re_request, cas_f).await?);
            Ok(blob_hashes)
        };
        upload_futures.push(Box::pin(fut));
    }

    let blob_hashes = if let Some(concurrency_limit) = max_concurrent_uploads {
        futures::stream::iter(upload_futures)
            .buffer_unordered(concurrency_limit)
            .try_collect::<Vec<Vec<String>>>()
            .await?
    } else {
        futures::future::try_join_all(upload_futures).await?
    };

    tracing::debug!("uploaded: {:?}", blob_hashes);
    Ok(UploadResponse {})
}

fn with_re_metadata<T>(
    t: T,
    metadata: &RemoteExecutionMetadata,
    use_fbcode_metadata: bool,
) -> tonic::Request<T> {
    // This creates a new Tonic request with attached metadata for the RE
    // backend. There are two cases here we need to support:
    //
    //   - Servers that abide by the remote execution apis defined with Bazel,
    //     AKA the "OSS RE API", which this package implements
    //   - The internal RE solution used at Meta, which uses a different API,
    //     but is compatible with the OSS RE API to some extent.
    //
    // The second case is supported only through attaching some metadata to the
    // request, which the fbcode RE service understands; and the reason for all
    // of this is that it allows this OSS client package to be tested inside of
    // fbcode builds within Meta. So there doesn't need to be a separate CI
    // check.
    //
    // However, we don't need it for FOSS builds of Buck2. And in theory we
    // could test the OSS Bazel API in the upstream GitHub CI, but doing it this
    // way is only a little ugly, it's hidden, and it helps ensure the internal
    // Meta builds catch those issues earlier.

    let mut msg = tonic::Request::new(t);

    if use_fbcode_metadata {
        // This is pretty ugly, but the protobuf spec that defines this is
        // internal, so considering field numbers need to be stable anyway (=
        // low risk), and this is not used in prod (= low impact if this goes
        // wrong), we just inline it here. This is a small hack that lets us use
        // our internal RE using this GRPC client for testing.
        //
        // This is defined in `fbcode/remote_execution/re_cas_common/grpc/proto/metadata.proto`.
        #[derive(prost::Message)]
        struct Metadata {
            #[prost(message, optional, tag = "15")]
            platform: Option<crate::grpc::Platform>,
            #[prost(string, optional, tag = "18")]
            use_case_id: Option<String>,
        }

        let mut encoded = Vec::new();
        Metadata {
            platform: metadata.platform.clone(),
            use_case_id: Some(metadata.use_case_id.clone()),
        }
        .encode(&mut encoded)
        .expect("Encoding into a Vec cannot not fail");

        msg.metadata_mut()
            .insert_bin("re-metadata-bin", MetadataValue::from_bytes(&encoded));
    } else {
        let mut encoded = Vec::new();
        RequestMetadata {
            tool_details: Some(ToolDetails {
                tool_name: "buck2".to_owned(),
                // TODO(#503): Pull the BuckVersion::get_unique_id() from BuckDaemon
                tool_version: "0.1.0".to_owned(),
            }),
            action_id: "".to_owned(),
            tool_invocation_id: metadata
                .buck_info
                .as_ref()
                .map_or(String::new(), |buck_info| buck_info.build_id.clone()),
            correlated_invocations_id: "".to_owned(),
            action_mnemonic: "".to_owned(),
            target_id: "".to_owned(),
            configuration_id: "".to_owned(),
        }
        .encode(&mut encoded)
        .expect("Encoding into a Vec cannot not fail");

        msg.metadata_mut().insert_bin(
            "build.bazel.remote.execution.v2.requestmetadata-bin",
            MetadataValue::from_bytes(&encoded),
        );
    };
    msg
}

fn with_re_metadata_timeout<T>(
    t: T,
    metadata: RemoteExecutionMetadata,
    use_fbcode_metadata: bool,
    timeout: Duration,
) -> tonic::Request<T> {
    let mut request = with_re_metadata(t, &metadata, use_fbcode_metadata);
    request.set_timeout(timeout);
    request
}

/// Replace occurrences of $FOO in a string with the value of the env var $FOO.
fn substitute_env_vars(s: &str) -> anyhow::Result<String> {
    substitute_env_vars_impl(s, |v| std::env::var(v))
}

fn substitute_env_vars_impl(
    s: &str,
    getter: impl Fn(&str) -> Result<String, VarError>,
) -> anyhow::Result<String> {
    static ENV_REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("\\$[a-zA-Z_][a-zA-Z_0-9]*").unwrap());

    let mut out = String::with_capacity(s.len());
    let mut last_idx = 0;

    for mat in ENV_REGEX.find_iter(s) {
        out.push_str(&s[last_idx..mat.start()]);
        let var = &mat.as_str()[1..];
        let val = getter(var).with_context(|| format!("Error substituting `{}`", mat.as_str()))?;
        out.push_str(&val);
        last_idx = mat.end();
    }

    if last_idx < s.len() {
        out.push_str(&s[last_idx..s.len()]);
    }

    Ok(out)
}

#[cfg(test)]
mod goaway_tests;

#[cfg(test)]
mod tests {
    use core::sync::atomic::Ordering;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU16;

    use futures::FutureExt;
    use re_grpc_proto::build::bazel::remote::execution::v2::ActionCacheUpdateCapabilities;
    use re_grpc_proto::build::bazel::remote::execution::v2::FastCdc2020Params;
    use re_grpc_proto::build::bazel::remote::execution::v2::batch_read_blobs_response;
    use re_grpc_proto::build::bazel::remote::execution::v2::batch_update_blobs_response;

    use super::*;

    async fn upload_impl<Byt, Cas>(
        names: &BlobNames,
        request: UploadRequest,
        bystream_compressor: Option<Compressor>,
        max_total_batch_size: usize,
        max_concurrent_uploads: Option<usize>,
        cas_f: impl Fn(BatchUpdateBlobsRequest) -> Cas + Sync + Send + Copy,
        bystream_fut: impl Fn(ReceiverStream<WriteRequest>) -> Byt + Sync + Send + Copy,
    ) -> anyhow::Result<UploadResponse>
    where
        Cas: Future<Output = anyhow::Result<BatchUpdateBlobsResponse>> + Send,
        Byt: Future<Output = anyhow::Result<WriteResponse>> + Send,
    {
        super::upload_impl(
            names,
            request,
            bystream_compressor,
            None,
            max_total_batch_size,
            DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD,
            max_concurrent_uploads,
            &ActiveTransferRegistry::new(),
            cas_f,
            bystream_fut,
        )
        .await
    }

    const OP: &str = "operations/action-1";

    type ScriptedItem = Result<Operation, tonic::Status>;

    /// One scripted call to the opener: either a stream of messages, or a failure
    /// of the call itself. The distinction matters — tonic reports a server that
    /// rejects a streaming RPC outright when the call is opened, not when the
    /// stream is first read.
    type ScriptedCall = Result<Vec<ScriptedItem>, tonic::Status>;

    fn progress_op(stage: execution_stage::Value) -> Operation {
        Operation {
            name: OP.to_owned(),
            metadata: Some(prost_types::Any {
                type_url: String::new(),
                value: ExecuteOperationMetadata {
                    stage: stage as i32,
                    ..Default::default()
                }
                .encode_to_vec(),
            }),
            ..Default::default()
        }
    }

    fn done_op() -> Operation {
        response_op(GExecuteResponse {
            result: Some(ActionResult {
                execution_metadata: Some(ExecutedActionMetadata::default()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// A finished operation whose `ExecuteResponse.status` is `code`.
    fn failed_response_op(code: TCode, message: &str) -> Operation {
        response_op(GExecuteResponse {
            status: Some(Status {
                code: code.0,
                message: message.to_owned(),
                ..Default::default()
            }),
            result: Some(ActionResult {
                execution_metadata: Some(ExecutedActionMetadata::default()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// A finished operation that carries `code` in `Operation.error` instead of a
    /// response.
    fn error_op(code: TCode, message: &str) -> Operation {
        Operation {
            name: OP.to_owned(),
            done: true,
            result: Some(OpResult::Error(Status {
                code: code.0,
                message: message.to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn response_op(response: GExecuteResponse) -> Operation {
        Operation {
            name: OP.to_owned(),
            done: true,
            result: Some(OpResult::Response(prost_types::Any {
                type_url: String::new(),
                value: response.encode_to_vec(),
            })),
            ..Default::default()
        }
    }

    /// Drives `execution_progress_stream` over one scripted stream per call to
    /// the opener, returning the events yielded and the `resume` argument each
    /// call was made with — `None` for `Execute`, `Some(name)` for
    /// `WaitExecution`.
    async fn run_scripted(
        attempts: Vec<ScriptedCall>,
    ) -> (
        Vec<anyhow::Result<ExecuteWithProgressResponse>>,
        Vec<Option<String>>,
    ) {
        let attempts = Arc::new(Mutex::new(VecDeque::from(attempts)));
        let calls = Arc::new(Mutex::new(Vec::new()));

        let open = {
            let attempts = attempts.dupe();
            let calls = calls.dupe();
            move |resume: Option<String>| {
                let attempts = attempts.dupe();
                let calls = calls.dupe();
                async move {
                    calls.lock().unwrap().push(resume);
                    let script = attempts
                        .lock()
                        .unwrap()
                        .pop_front()
                        .context("opener called more often than scripted")?;
                    anyhow::Ok(futures::stream::iter(script?).boxed())
                }
                .boxed()
            }
        };

        let events = execution_progress_stream(open, 0).collect().await;
        let calls = calls.lock().unwrap().clone();
        (events, calls)
    }

    fn stages(events: &[anyhow::Result<ExecuteWithProgressResponse>]) -> Vec<Stage> {
        events
            .iter()
            .map(|e| e.as_ref().unwrap().stage)
            .collect::<Vec<_>>()
    }

    #[tokio::test(start_paused = true)]
    async fn execution_resumes_a_named_operation_with_wait_execution() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Queued)),
                Err(tonic::Status::unavailable("connection reset")),
            ]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, Some(OP.to_owned())]);
        assert_eq!(stages(&events), vec![Stage::QUEUED, Stage::COMPLETED]);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_restarts_when_it_fails_before_the_operation_is_named() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![Err(tonic::Status::unavailable("no backends"))]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, None]);
        assert_eq!(stages(&events), vec![Stage::COMPLETED]);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_retries_a_call_that_fails_when_opened() {
        let (events, calls) = run_scripted(vec![
            Err(tonic::Status::unavailable("no backends")),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, None]);
        assert_eq!(stages(&events), vec![Stage::COMPLETED]);
    }

    /// The realistic shape: a server that no longer knows the operation rejects
    /// `WaitExecution` when the call is opened.
    #[tokio::test(start_paused = true)]
    async fn execution_restarts_when_resuming_is_rejected_as_not_found() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Executing)),
                Err(tonic::Status::unavailable("goaway")),
            ]),
            Err(tonic::Status::not_found("unknown operation")),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, Some(OP.to_owned()), None]);
        assert_eq!(stages(&events), vec![Stage::EXECUTING, Stage::COMPLETED]);
    }

    /// A server without `WaitExecution` support has to fall back the same way.
    #[tokio::test(start_paused = true)]
    async fn execution_restarts_when_resuming_is_unimplemented() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Executing)),
                Err(tonic::Status::unavailable("goaway")),
            ]),
            Err(tonic::Status::unimplemented("WaitExecution")),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, Some(OP.to_owned()), None]);
        assert_eq!(stages(&events), vec![Stage::EXECUTING, Stage::COMPLETED]);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_restarts_when_the_server_lost_the_operation_mid_stream() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Executing)),
                Err(tonic::Status::unavailable("goaway")),
            ]),
            Ok(vec![Err(tonic::Status::not_found("unknown operation"))]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, Some(OP.to_owned()), None]);
        assert_eq!(stages(&events), vec![Stage::EXECUTING, Stage::COMPLETED]);
    }

    /// REAPI allows a stream to end without a response when execution outlives a
    /// connection, so an action can close and resume far more often than either
    /// limit allows — and still have its whole retry budget for a real failure.
    #[tokio::test(start_paused = true)]
    async fn execution_resumes_after_a_clean_close_without_spending_retries() {
        let closes = (MAX_EMPTY_RESUMES + MAX_EXECUTION_RETRIES) * 3;

        let mut attempts = Vec::new();
        for _ in 0..=closes {
            attempts.push(Ok(vec![Ok(progress_op(execution_stage::Value::Executing))]));
        }
        for _ in 0..MAX_EXECUTION_RETRIES {
            attempts.push(Ok(vec![Err(tonic::Status::unavailable(
                "connection reset",
            ))]));
        }
        attempts.push(Ok(vec![Ok(done_op())]));

        let (events, calls) = run_scripted(attempts).await;

        assert_eq!(calls.len() as u32, closes + MAX_EXECUTION_RETRIES + 2);
        assert!(calls[1..].iter().all(|c| c.as_deref() == Some(OP)));
        assert_eq!(
            events.last().unwrap().as_ref().unwrap().stage,
            Stage::COMPLETED,
            "the retry budget survived every resume"
        );
    }

    /// `WaitExecution` must report current status immediately, so a resume that
    /// reports nothing is a broken server and must not loop forever.
    #[tokio::test(start_paused = true)]
    async fn execution_gives_up_on_a_server_that_resumes_without_reporting() {
        let mut attempts = vec![Ok(vec![Ok(progress_op(execution_stage::Value::Executing))])];
        for _ in 0..(MAX_EMPTY_RESUMES + 1) {
            attempts.push(Ok(vec![]));
        }

        let (events, calls) = run_scripted(attempts).await;

        assert_eq!(calls.len() as u32, MAX_EMPTY_RESUMES + 1);
        let Err(err) = events.last().unwrap() else {
            panic!("expected the resume loop to give up")
        };
        assert!(format!("{err:#}").contains("without the server reporting anything"));
    }

    /// Permanent for a fresh `Execute` — a bad instance name, or an endpoint with
    /// no execution service — so it must not buy the whole retry budget.
    #[tokio::test(start_paused = true)]
    async fn execution_does_not_retry_not_found_from_a_fresh_execute() {
        let (events, calls) =
            run_scripted(vec![Err(tonic::Status::not_found("no such instance"))]).await;

        assert_eq!(calls, vec![None]);
        let Err(err) = &events[0] else {
            panic!("expected the status to be surfaced")
        };
        assert!(format!("{err:#}").contains("Failed to start remote execution"));
    }

    #[tokio::test(start_paused = true)]
    async fn execution_does_not_retry_unimplemented_from_a_fresh_execute() {
        let (_events, calls) = run_scripted(vec![Err(tonic::Status::unimplemented(
            "no Execution service",
        ))])
        .await;

        assert_eq!(calls, vec![None]);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_fails_when_it_closes_before_naming_an_operation() {
        let (events, calls) = run_scripted(vec![Ok(vec![])]).await;

        assert_eq!(calls, vec![None]);
        let Err(err) = &events[0] else {
            panic!("expected a hard error")
        };
        assert!(format!("{err:#}").contains("terminated with no result"));
    }

    /// Progress is forwarded verbatim; keeping the caller's view consistent is
    /// the caller's job.
    #[tokio::test(start_paused = true)]
    async fn execution_forwards_replayed_stages() {
        let (events, _calls) = run_scripted(vec![
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Queued)),
                Ok(progress_op(execution_stage::Value::Executing)),
                Err(tonic::Status::unavailable("goaway")),
            ]),
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Queued)),
                Ok(progress_op(execution_stage::Value::Executing)),
                Ok(done_op()),
            ]),
        ])
        .await;

        assert_eq!(
            stages(&events),
            vec![
                Stage::QUEUED,
                Stage::EXECUTING,
                Stage::QUEUED,
                Stage::EXECUTING,
                Stage::COMPLETED
            ]
        );
    }

    /// A command that exits non-zero ran to completion: REAPI reports it with an
    /// `OK` status, and it reaches the caller as a response, not an error.
    #[tokio::test(start_paused = true)]
    async fn execution_does_not_retry_a_nonzero_exit_code() {
        let op = response_op(GExecuteResponse {
            result: Some(ActionResult {
                exit_code: 1,
                execution_metadata: Some(ExecutedActionMetadata::default()),
                ..Default::default()
            }),
            ..Default::default()
        });

        let (events, calls) = run_scripted(vec![Ok(vec![Ok(op)])]).await;

        assert_eq!(calls, vec![None]);
        let event = events[0]
            .as_ref()
            .expect("expected the response to be delivered");
        assert_eq!(
            event
                .execute_response
                .as_ref()
                .map(|r| r.action_result.exit_code),
            Some(1)
        );
    }

    /// The timeout is the action's own verdict, and running it again would only
    /// time out again, even though the server attached a result.
    #[tokio::test(start_paused = true)]
    async fn execution_does_not_retry_a_timed_out_action() {
        let op = failed_response_op(TCode::DEADLINE_EXCEEDED, "action timed out");

        let (events, calls) = run_scripted(vec![Ok(vec![Ok(op)])]).await;

        assert_eq!(calls, vec![None]);
        let Err(err) = &events[0] else {
            panic!("expected the timeout to be surfaced")
        };
        assert!(format!("{err:#}").contains("action timed out"));
    }

    #[tokio::test(start_paused = true)]
    async fn execution_does_not_retry_a_permanent_operation_error() {
        let op = error_op(TCode::INVALID_ARGUMENT, "operation rejected");

        let (events, calls) = run_scripted(vec![Ok(vec![Ok(op)])]).await;

        assert_eq!(calls, vec![None]);
        let Err(err) = &events[0] else {
            panic!("expected the operation error to be surfaced")
        };
        assert!(format!("{err:#}").contains("operation rejected"));
    }

    /// It can be the action asking for more than any worker offers, where running
    /// it again only adds load.
    #[tokio::test(start_paused = true)]
    async fn execution_does_not_retry_resource_exhaustion() {
        let op = failed_response_op(TCode::RESOURCE_EXHAUSTED, "out of quota");

        let (events, calls) = run_scripted(vec![Ok(vec![Ok(op)])]).await;

        assert_eq!(calls, vec![None]);
        let Err(err) = &events[0] else {
            panic!("expected the exhaustion to be surfaced")
        };
        assert!(format!("{err:#}").contains("out of quota"));
    }

    /// The operation is over, so resuming it with `WaitExecution` would only
    /// report the same failure.
    #[tokio::test(start_paused = true)]
    async fn execution_restarts_after_a_transient_operation_error() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![Ok(error_op(TCode::UNAVAILABLE, "io exception"))]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, None]);
        assert_eq!(stages(&events), vec![Stage::COMPLETED]);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_restarts_after_an_internal_action_status() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![Ok(failed_response_op(TCode::INTERNAL, "worker lost"))]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None, None]);
        assert_eq!(stages(&events), vec![Stage::COMPLETED]);
    }

    /// Every restart runs the action again, so restarts draw on the same budget as
    /// reconnecting does.
    #[tokio::test(start_paused = true)]
    async fn execution_stops_restarting_once_the_budget_is_spent() {
        let attempts = (0..=MAX_EXECUTION_RETRIES)
            .map(|_| Ok(vec![Ok(error_op(TCode::UNAVAILABLE, "io exception"))]))
            .collect();

        let (events, calls) = run_scripted(attempts).await;

        assert_eq!(calls.len() as u32, MAX_EXECUTION_RETRIES + 1);
        let Err(err) = &events[0] else {
            panic!("expected the last operation error to be surfaced")
        };
        assert_eq!(
            err.downcast_ref::<REClientError>().map(|e| e.code),
            Some(TCode::UNAVAILABLE)
        );
    }

    #[test]
    fn execution_restarts_only_on_transient_statuses() {
        let expected = [
            (TCode::CANCELLED, false),
            (TCode::UNKNOWN, true),
            (TCode::INVALID_ARGUMENT, false),
            (TCode::DEADLINE_EXCEEDED, false),
            (TCode::NOT_FOUND, false),
            (TCode::ALREADY_EXISTS, false),
            (TCode::PERMISSION_DENIED, false),
            (TCode::RESOURCE_EXHAUSTED, false),
            (TCode::FAILED_PRECONDITION, false),
            (TCode::ABORTED, true),
            (TCode::OUT_OF_RANGE, false),
            (TCode::UNIMPLEMENTED, false),
            (TCode::INTERNAL, true),
            (TCode::UNAVAILABLE, true),
            (TCode::DATA_LOSS, false),
            (TCode::UNAUTHENTICATED, false),
        ];

        let actual = expected.map(|(code, _)| (code, is_transient_execution_status(code)));

        assert_eq!(actual, expected);
    }

    /// Restarting would re-run an action that already used up its timeout, but
    /// resuming a named operation costs nothing.
    #[tokio::test(start_paused = true)]
    async fn execution_only_retries_deadline_exceeded_when_it_can_resume() {
        let (_events, calls) = run_scripted(vec![Ok(vec![Err(tonic::Status::deadline_exceeded(
            "too slow",
        ))])])
        .await;
        assert_eq!(calls, vec![None]);

        let (events, calls) = run_scripted(vec![
            Ok(vec![
                Ok(progress_op(execution_stage::Value::Executing)),
                Err(tonic::Status::deadline_exceeded("too slow")),
            ]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;
        assert_eq!(calls, vec![None, Some(OP.to_owned())]);
        assert_eq!(stages(&events), vec![Stage::EXECUTING, Stage::COMPLETED]);
    }

    #[tokio::test(start_paused = true)]
    async fn execution_gives_up_once_the_budget_is_spent() {
        let attempts = (0..=MAX_EXECUTION_RETRIES)
            .map(|_| Ok(vec![Err(tonic::Status::unavailable("connection reset"))]))
            .collect();

        let (events, calls) = run_scripted(attempts).await;

        assert_eq!(calls.len() as u32, MAX_EXECUTION_RETRIES + 1);
        let Err(err) = &events[0] else {
            panic!("expected the last status to be surfaced")
        };
        assert!(err.chain().any(|c| {
            c.downcast_ref::<tonic::Status>()
                .is_some_and(|s| s.code() == tonic::Code::Unavailable)
        }));
    }

    /// Opening is deferred into the stream, so this is the only thing that still
    /// says a call never got off the ground.
    #[tokio::test(start_paused = true)]
    async fn execution_reports_a_call_that_never_opened() {
        let attempts = (0..=MAX_EXECUTION_RETRIES)
            .map(|_| Err(tonic::Status::unavailable("no backends")))
            .collect();

        let (events, calls) = run_scripted(attempts).await;

        assert_eq!(calls.len() as u32, MAX_EXECUTION_RETRIES + 1);
        let Err(err) = &events[0] else {
            panic!("expected the open failure to be surfaced")
        };
        assert!(format!("{err:#}").contains("Failed to start remote execution"));
    }

    #[tokio::test(start_paused = true)]
    async fn execution_stops_once_a_response_arrives() {
        let (events, calls) = run_scripted(vec![Ok(vec![Ok(done_op())])]).await;

        assert_eq!(calls, vec![None]);
        assert_eq!(stages(&events), vec![Stage::COMPLETED]);
    }

    /// Whatever the connection says after the response is moot — resuming would
    /// only fetch the same completed operation again.
    #[tokio::test(start_paused = true)]
    async fn execution_stops_even_if_the_stream_then_errors() {
        let (events, calls) = run_scripted(vec![
            Ok(vec![
                Ok(done_op()),
                Err(tonic::Status::unavailable("connection reset")),
            ]),
            Ok(vec![Ok(done_op())]),
        ])
        .await;

        assert_eq!(calls, vec![None]);
        assert_eq!(stages(&events), vec![Stage::COMPLETED]);
    }

    pub(super) fn test_re_runtime_opts() -> RERuntimeOpts {
        RERuntimeOpts {
            use_fbcode_metadata: false,
            max_concurrent_uploads_per_action: None,
            cas_ttl_secs: 0,
            find_missing_blobs_batch_size: 100,
            batch_read_zstd: false,
            remote_cache_chunking: false,
            remote_cache_compression_threshold: DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD,
            retries: DEFAULT_RETRIES,
            retry_max_delay_ms: DEFAULT_RETRY_MAX_DELAY_MILLIS,
            grpc_request_timeout: Duration::from_secs(DEFAULT_GRPC_REQUEST_TIMEOUT_SECS),
            bytestream_progress_timeout: Duration::from_secs(
                DEFAULT_BYTESTREAM_PROGRESS_TIMEOUT_SECS,
            ),
        }
    }

    #[test]
    fn test_capability_names_are_readable() {
        assert_eq!(
            compressor_names(&[Compressor::Zstd, Compressor::Brotli]),
            "zstd,brotli"
        );
        assert_eq!(compressor_names(&[]), "<none>");
        assert_eq!(
            priority_range_names(&[
                PriorityRange {
                    min_priority: 1,
                    max_priority: 10,
                },
                PriorityRange {
                    min_priority: 20,
                    max_priority: 30,
                },
            ]),
            "1-10,20-30"
        );
        assert_eq!(priority_range_names(&[]), "<unknown>");
    }

    #[test]
    fn test_default_capabilities_are_disabled() {
        assert!(!action_cache_update_enabled_from_capabilities(None));
        assert!(!action_cache_update_enabled_from_capabilities(Some(
            &CacheCapabilities::default()
        )));
        assert!(action_cache_update_enabled_from_capabilities(Some(
            &CacheCapabilities {
                action_cache_update_capabilities: Some(ActionCacheUpdateCapabilities {
                    update_enabled: true,
                }),
                ..Default::default()
            }
        )));

        assert!(!execution_enabled_from_capabilities(None));
        assert!(!execution_enabled_from_capabilities(Some(
            &ExecutionCapabilities::default()
        )));
        assert!(execution_enabled_from_capabilities(Some(
            &ExecutionCapabilities {
                exec_enabled: true,
                ..Default::default()
            }
        )));
    }

    fn test_digest(hash: &str, size_in_bytes: i64) -> TDigest {
        TDigest {
            hash: hash.to_owned(),
            size_in_bytes,
            ..Default::default()
        }
    }

    #[test]
    fn test_validate_upload_request_sizes_allows_unknown_limit() -> anyhow::Result<()> {
        validate_upload_request_sizes(
            &UploadRequest {
                inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                    blob: vec![0; 4],
                    digest: test_digest("aa", 4),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            None,
        )?;

        Ok(())
    }

    #[test]
    fn test_validate_upload_request_sizes_rejects_oversized_blob() {
        let err = validate_upload_request_sizes(
            &UploadRequest {
                inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                    blob: vec![0; 11],
                    digest: test_digest("aa", 11),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            Some(10),
        )
        .unwrap_err();
        let err = format!("{err:#}");

        assert!(err.contains("oversized inlined blob"));
        assert!(err.contains("max_cas_blob_size_bytes 10"));
    }

    #[test]
    fn test_validate_upload_request_sizes_checks_files_and_directories() {
        let file_err = validate_upload_request_sizes(
            &UploadRequest {
                files_with_digest: Some(vec![NamedDigest {
                    name: "file.out".to_owned(),
                    digest: test_digest("bb", 12),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            Some(10),
        )
        .unwrap_err()
        .to_string();

        assert!(file_err.contains("oversized file `file.out`"));

        let directory_err = validate_upload_request_sizes(
            &UploadRequest {
                directories: Some(vec![Path {
                    path: "tree".to_owned(),
                    digest: Some(test_digest("cc", 13)),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            Some(10),
        )
        .unwrap_err()
        .to_string();

        assert!(directory_err.contains("oversized directory `tree`"));
    }

    #[test]
    fn test_validate_batch_update_blobs_response_checks_digests() -> anyhow::Result<()> {
        let digest1 = tdigest_to(&test_digest("aa", 1));
        let digest2 = tdigest_to(&test_digest("bb", 2));

        validate_batch_update_blobs_response(
            &[digest1.clone(), digest2.clone()],
            &BatchUpdateBlobsResponse {
                responses: vec![
                    batch_update_blobs_response::Response {
                        digest: Some(digest2.clone()),
                        status: Some(Status::default()),
                    },
                    batch_update_blobs_response::Response {
                        digest: Some(digest1.clone()),
                        status: Some(Status::default()),
                    },
                ],
            },
        )?;

        let missing = validate_batch_update_blobs_response(
            &[digest1.clone(), digest2.clone()],
            &BatchUpdateBlobsResponse {
                responses: vec![batch_update_blobs_response::Response {
                    digest: Some(digest1.clone()),
                    status: Some(Status::default()),
                }],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("missing digest"));

        let unexpected = validate_batch_update_blobs_response(
            &[digest1],
            &BatchUpdateBlobsResponse {
                responses: vec![batch_update_blobs_response::Response {
                    digest: Some(digest2),
                    status: Some(Status::default()),
                }],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(unexpected.contains("unexpected digest"));

        let failed = validate_batch_update_blobs_response(
            &[tdigest_to(&test_digest("cc", 3))],
            &BatchUpdateBlobsResponse {
                responses: vec![batch_update_blobs_response::Response {
                    digest: Some(tdigest_to(&test_digest("cc", 3))),
                    status: Some(Status {
                        code: Code::InvalidArgument as i32,
                        message: "bad digest".to_owned(),
                        ..Default::default()
                    }),
                }],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(failed.contains("bad digest"));

        Ok(())
    }

    #[tokio::test]
    async fn retry_grpc_request_preserves_exhausted_status_code() {
        let result: anyhow::Result<()> =
            retry_grpc_request(0, Duration::from_millis(1), || async {
                Err(anyhow::Error::from(tonic::Status::unavailable(
                    "cache down",
                )))
            })
            .await;

        let err = result.unwrap_err();
        let err = err.downcast_ref::<REClientError>().expect("REClientError");
        assert_eq!(err.code, TCode::UNAVAILABLE);
    }

    fn digest_for_test_data(data: &[u8]) -> TDigest {
        TDigest {
            hash: hex::encode(Sha256::digest(data)),
            size_in_bytes: data.len() as i64,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_retry_unauthenticated() {
        let attempts = AtomicU16::new(0);
        let err = retry(|| async {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err::<(), _>(
                anyhow::Error::new(tonic::Status::unauthenticated("no creds"))
                    .context("FindMissingBlobs failed"),
            )
        })
        .await
        .unwrap_err();

        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        let re_error = err.downcast_ref::<REClientError>().unwrap();
        assert_eq!(re_error.code, TCode::UNAUTHENTICATED);
        assert_eq!(re_error.group, TCodeReasonGroup::UNKNOWN);
        assert_eq!(re_error.message, "no creds");
        assert!(err.downcast_ref::<tonic::Status>().is_some());
        assert!(format!("{err:#}").contains("FindMissingBlobs failed"));
    }

    #[tokio::test]
    async fn test_retry_exhausted() {
        let attempts = AtomicU16::new(0);
        let err = retry(|| async {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err::<(), _>(anyhow::Error::new(tonic::Status::unavailable("offline")))
        })
        .await
        .unwrap_err();

        assert_eq!(attempts.load(Ordering::Relaxed), 5);
        assert_eq!(
            err.downcast_ref::<REClientError>().unwrap().code,
            TCode::UNAVAILABLE
        );
        assert!(err.downcast_ref::<tonic::Status>().is_some());
    }

    #[test]
    fn test_normalize_re_error_io_wrapped() {
        let io = io::Error::other(tonic::Status::unauthenticated("no creds"));
        let err = normalize_re_error(anyhow::Error::new(io).context("stream error"));
        assert_eq!(
            err.downcast_ref::<REClientError>().unwrap().code,
            TCode::UNAUTHENTICATED
        );
        assert!(err.downcast_ref::<io::Error>().is_some());
        assert!(format!("{err:#}").contains("stream error"));
    }

    #[test]
    fn test_normalize_re_error_preserves_classification() {
        let err = anyhow::Error::new(tonic::Status::unauthenticated("no creds"))
            .context(REClientError {
                message: "denied".to_owned(),
                code: TCode::PERMISSION_DENIED,
                group: TCodeReasonGroup::USER_BAD_CERTS,
            })
            .context("upload failed")
            .context("remote action failed");
        let diagnostic = format!("{err:#}");
        let err = normalize_re_error(err);
        let re_error = err.downcast_ref::<REClientError>().unwrap();
        assert_eq!(re_error.code, TCode::PERMISSION_DENIED);
        assert_eq!(re_error.group, TCodeReasonGroup::USER_BAD_CERTS);
        assert_eq!(re_error.message, "denied");
        assert_eq!(format!("{err:#}"), diagnostic);
        assert!(err.downcast_ref::<tonic::Status>().is_some());
    }

    #[test]
    fn test_normalize_re_error_without_status() {
        let err = normalize_re_error(anyhow::anyhow!("plain error with no grpc status"));
        assert!(err.downcast_ref::<REClientError>().is_none());
        assert_eq!(err.to_string(), "plain error with no grpc status");
    }

    #[tokio::test]
    async fn test_download_named() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;

        let blob1 = vec![1, 2, 3];
        let blob2 = vec![4, 5, 6];
        let digest1 = digest_for_test_data(&blob1);
        let digest2 = digest_for_test_data(&blob2);

        let req = DownloadRequest {
            file_digests: Some(vec![
                NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path1.to_owned(),
                        digest: digest1.clone(),
                        ..Default::default()
                    },
                    is_executable: true,
                    ..Default::default()
                },
                NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path2.to_owned(),
                        digest: digest2.clone(),
                        ..Default::default()
                    },
                    is_executable: false,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![
                // Reply out of order
                batch_read_blobs_response::Response {
                    digest: Some(tdigest_to(&digest2)),
                    data: blob2.clone(),
                    ..Default::default()
                },
                batch_read_blobs_response::Response {
                    digest: Some(tdigest_to(&digest1)),
                    data: blob1.clone(),
                    ..Default::default()
                },
            ],
        };

        download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            10000,
            &ActiveTransferRegistry::new(),
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                let digest2 = digest2.clone();
                async move {
                    assert_eq!(req.digests.len(), 2);
                    assert_eq!(req.digests[0], tdigest_to(&digest1));
                    assert_eq!(req.digests[1], tdigest_to(&digest2));
                    Ok(res.clone())
                }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await?;

        assert_eq!(tokio::fs::read(&path1).await?, vec![1, 2, 3]);
        assert_eq!(tokio::fs::read(&path2).await?, vec![4, 5, 6]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                tokio::fs::metadata(&path1).await?.permissions().mode() & 0o111,
                0o111
            );
            assert_eq!(
                tokio::fs::metadata(&path2).await?.permissions().mode() & 0o111,
                0o000
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_download_large_named() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;

        let blob1 = vec![1, 2, 3];
        let digest1 = digest_for_test_data(&blob1);

        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];

        let digest2 = digest_for_test_data(&blob_data);

        let req = DownloadRequest {
            file_digests: Some(vec![
                NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path1.to_owned(),
                        digest: digest1.clone(),
                        ..Default::default()
                    },
                    is_executable: true,
                    ..Default::default()
                },
                NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path2.to_owned(),
                        digest: digest2.clone(),
                        ..Default::default()
                    },
                    is_executable: false,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![
                // Reply out of order
                batch_read_blobs_response::Response {
                    digest: Some(tdigest_to(&digest1)),
                    data: blob1.clone(),
                    ..Default::default()
                },
            ],
        };

        let read_response1 = ReadResponse {
            data: blob_data[..10].to_vec(),
        };
        let read_response2 = ReadResponse {
            data: blob_data[10..].to_vec(),
        };

        download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            10,
            &ActiveTransferRegistry::new(), // kept small to simulate a large file download
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                async move {
                    assert_eq!(req.digests.len(), 1);
                    assert_eq!(req.digests[0], tdigest_to(&digest1));
                    Ok(res.clone())
                }
            },
            |req| {
                let read_response1 = read_response1.clone();
                let read_response2 = read_response2.clone();
                let digest2 = digest2.clone();
                async move {
                    assert_eq!(req.resource_name, format!("blobs/{}/18", digest2.hash));
                    anyhow::Ok(Box::pin(futures::stream::iter(vec![
                        Ok(read_response1),
                        Ok(read_response2),
                    ])))
                }
            },
            || async {},
        )
        .await?;

        assert_eq!(tokio::fs::read(&path1).await?, vec![1, 2, 3]);
        assert_eq!(tokio::fs::read(&path2).await?, blob_data);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                tokio::fs::metadata(&path1).await?.permissions().mode() & 0o111,
                0o111
            );
            assert_eq!(
                tokio::fs::metadata(&path2).await?.permissions().mode() & 0o111,
                0o000
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_download_inlined() -> anyhow::Result<()> {
        let blob1 = vec![1, 2, 3];
        let blob2 = vec![4, 5, 6];
        let digest1 = &digest_for_test_data(&blob1);
        let digest2 = &digest_for_test_data(&blob2);

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest1.clone(), digest2.clone()]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![
                // Reply out of order
                batch_read_blobs_response::Response {
                    digest: Some(tdigest_to(&digest2)),
                    data: blob2.clone(),
                    ..Default::default()
                },
                batch_read_blobs_response::Response {
                    digest: Some(tdigest_to(&digest1)),
                    data: blob1.clone(),
                    ..Default::default()
                },
            ],
        };

        let res = download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            100000,
            &ActiveTransferRegistry::new(),
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                let digest2 = digest2.clone();
                async move {
                    assert_eq!(req.digests.len(), 2);
                    assert_eq!(req.digests[0], tdigest_to(&digest1));
                    assert_eq!(req.digests[1], tdigest_to(&digest2));
                    Ok(res)
                }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await?;

        let inlined_blobs = res.inlined_blobs.unwrap();

        assert_eq!(inlined_blobs.len(), 2);

        assert_eq!(inlined_blobs[0].digest, *digest1);
        assert_eq!(inlined_blobs[0].blob, blob1);

        assert_eq!(inlined_blobs[1].digest, *digest2);
        assert_eq!(inlined_blobs[1].blob, blob2);

        Ok(())
    }

    #[tokio::test]
    async fn test_download_multiple_batches() -> anyhow::Result<()> {
        let blob_data = vec![0, 1, 2];
        let digest1 = &digest_for_test_data(&blob_data);
        let digest2 = &digest_for_test_data(&blob_data);
        let digest3 = &digest_for_test_data(&blob_data);
        let digest4 = &digest_for_test_data(&blob_data);
        let digest5 = &digest_for_test_data(&blob_data);
        let digest6 = &digest_for_test_data(&blob_data);

        let digests = vec![
            digest1.clone(),
            digest2.clone(),
            digest3.clone(),
            digest4.clone(),
            digest5.clone(),
            digest6.clone(),
        ];

        let req = DownloadRequest {
            inlined_digests: Some(digests.clone()),
            ..Default::default()
        };

        let counter = AtomicU16::new(0);

        let res = download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            7,
            &ActiveTransferRegistry::new(),
            |req| {
                counter.fetch_add(1, Ordering::Relaxed);
                let res = BatchReadBlobsResponse {
                    responses: req
                        .digests
                        .iter()
                        .map(|d| batch_read_blobs_response::Response {
                            digest: Some(d.clone()),
                            data: blob_data.clone(),
                            ..Default::default()
                        })
                        .collect::<Vec<_>>(),
                };
                async { Ok(res) }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await?;

        let inlined_blobs = res.inlined_blobs.unwrap();

        assert_eq!(inlined_blobs.len(), digests.len());
        assert_eq!(counter.load(Ordering::Relaxed), 3);

        Ok(())
    }

    #[tokio::test]
    async fn test_download_large_inlined() -> anyhow::Result<()> {
        let blob1 = vec![1, 2, 3];
        let digest1 = &digest_for_test_data(&blob1);
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];
        let digest2 = &digest_for_test_data(&blob_data);

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest1.clone(), digest2.clone()]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![
                // Reply out of order
                batch_read_blobs_response::Response {
                    digest: Some(tdigest_to(&digest1)),
                    data: blob1.clone(),
                    ..Default::default()
                },
            ],
        };

        let read_response1 = ReadResponse {
            data: blob_data[..10].to_vec(),
        };
        let read_response2 = ReadResponse {
            data: blob_data[10..].to_vec(),
        };

        let res = download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            10,
            &ActiveTransferRegistry::new(), // intentionally small value to keep data in the test blobs small
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                async move {
                    assert_eq!(req.digests.len(), 1);
                    assert_eq!(req.digests[0], tdigest_to(&digest1));
                    Ok(res)
                }
            },
            |req| {
                let read_response1 = read_response1.clone();
                let read_response2 = read_response2.clone();
                let digest2 = digest2.clone();
                async move {
                    assert_eq!(req.resource_name, format!("blobs/{}/18", digest2.hash));
                    anyhow::Ok(Box::pin(futures::stream::iter(vec![
                        Ok(read_response1),
                        Ok(read_response2),
                    ])))
                }
            },
            || async {},
        )
        .await?;

        let inlined_blobs = res.inlined_blobs.unwrap();

        assert_eq!(inlined_blobs.len(), 2);

        assert_eq!(inlined_blobs[0].digest, *digest1);
        assert_eq!(inlined_blobs[0].blob, blob1);

        assert_eq!(inlined_blobs[1].digest, *digest2);
        assert_eq!(inlined_blobs[1].blob, blob_data);

        Ok(())
    }

    #[tokio::test]
    async fn test_download_empty() -> anyhow::Result<()> {
        let digest1 = &digest_for_test_data(&[]);

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest1.clone()]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse { responses: vec![] };

        let res = download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            100000,
            &ActiveTransferRegistry::new(),
            |req| {
                let res = res.clone();
                async move {
                    assert_eq!(req.digests.len(), 0);
                    Ok(res)
                }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await?;

        let inlined_blobs = res.inlined_blobs.unwrap();

        assert_eq!(inlined_blobs.len(), 1);

        assert_eq!(inlined_blobs[0].digest, *digest1);
        assert!(inlined_blobs[0].blob.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn test_download_inlined_size_mismatch_fails() -> anyhow::Result<()> {
        let digest1 = digest_for_test_data(&[1, 2, 3]);

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest1.clone()]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![batch_read_blobs_response::Response {
                digest: Some(tdigest_to(&digest1)),
                data: vec![1, 2],
                ..Default::default()
            }],
        };

        let err = match download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            100000,
            &ActiveTransferRegistry::new(),
            |_req| {
                let res = res.clone();
                async move { Ok(res) }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await
        {
            Ok(_) => anyhow::bail!("expected size mismatch error"),
            Err(err) => err,
        };

        assert!(
            err.chain()
                .any(|e| e.to_string().contains("Downloaded blob size mismatch"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_download_named_stream_size_mismatch_fails() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path = work.path().join("path");
        let path = path.to_str().context("tempdir is not utf8")?;

        let digest = digest_for_test_data(&[1; 18]);
        let req = DownloadRequest {
            file_digests: Some(vec![NamedDigestWithPermissions {
                named_digest: NamedDigest {
                    name: path.to_owned(),
                    digest: digest.clone(),
                    ..Default::default()
                },
                is_executable: false,
                ..Default::default()
            }]),
            ..Default::default()
        };

        let read_response = ReadResponse { data: vec![1; 17] };
        let err = match download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            10,
            &ActiveTransferRegistry::new(),
            |_req| async { Ok(BatchReadBlobsResponse { responses: vec![] }) },
            |req| {
                let read_response = read_response.clone();
                let digest = digest.clone();
                async move {
                    assert_eq!(req.resource_name, format!("blobs/{}/18", digest.hash));
                    anyhow::Ok(Box::pin(futures::stream::iter(vec![Ok(read_response)])))
                }
            },
            || async {},
        )
        .await
        {
            Ok(_) => anyhow::bail!("expected size mismatch error"),
            Err(err) => err,
        };

        assert!(
            err.chain()
                .any(|e| e.to_string().contains("Downloaded blob size mismatch"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_download_inlined_hash_mismatch_fails() -> anyhow::Result<()> {
        let digest = digest_for_test_data(&[1, 2, 3]);
        let req = DownloadRequest {
            inlined_digests: Some(vec![digest.clone()]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![batch_read_blobs_response::Response {
                digest: Some(tdigest_to(&digest)),
                data: vec![4, 5, 6],
                ..Default::default()
            }],
        };

        let err = match download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            100000,
            &ActiveTransferRegistry::new(),
            |_req| {
                let res = res.clone();
                async move { Ok(res) }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await
        {
            Ok(_) => anyhow::bail!("expected hash mismatch error"),
            Err(err) => err,
        };

        assert!(
            err.chain()
                .any(|e| e.to_string().contains("Downloaded blob hash mismatch"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_download_named_stream_hash_mismatch_fails() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path = work.path().join("path");
        let path = path.to_str().context("tempdir is not utf8")?;

        let expected_data = vec![1u8; 18];
        let actual_data = vec![2u8; 18];
        let digest = digest_for_test_data(&expected_data);
        let req = DownloadRequest {
            file_digests: Some(vec![NamedDigestWithPermissions {
                named_digest: NamedDigest {
                    name: path.to_owned(),
                    digest: digest.clone(),
                    ..Default::default()
                },
                is_executable: false,
                ..Default::default()
            }]),
            ..Default::default()
        };

        let read_response = ReadResponse {
            data: actual_data.clone(),
        };
        let err = match download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            10,
            &ActiveTransferRegistry::new(),
            |_req| async { Ok(BatchReadBlobsResponse { responses: vec![] }) },
            |req| {
                let read_response = read_response.clone();
                let digest = digest.clone();
                async move {
                    assert_eq!(req.resource_name, format!("blobs/{}/18", digest.hash));
                    anyhow::Ok(Box::pin(futures::stream::iter(vec![Ok(read_response)])))
                }
            },
            || async {},
        )
        .await
        {
            Ok(_) => anyhow::bail!("expected hash mismatch error"),
            Err(err) => err,
        };

        assert!(
            err.chain()
                .any(|e| e.to_string().contains("Downloaded blob hash mismatch"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_download_resource_name() -> anyhow::Result<()> {
        let digest1 = &digest_for_test_data(&[]);

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest1.clone()]),
            ..Default::default()
        };

        download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(Some("instance")),
            req,
            None,
            0,
            &ActiveTransferRegistry::new(),
            |_req| async { panic!("not called") },
            |req| async move {
                assert_eq!(
                    req.resource_name,
                    format!("instance/blobs/{}/0", digest1.hash)
                );
                anyhow::Ok(Box::pin(futures::stream::iter(vec![])))
            },
            || async {},
        )
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_upload_named() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, "aaa").await?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path2, "bbb").await?;

        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        };

        let digest2 = TDigest {
            hash: "bb".to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        };

        let req = UploadRequest {
            files_with_digest: Some(vec![
                NamedDigest {
                    name: path1.to_owned(),
                    digest: digest1.clone(),
                    ..Default::default()
                },
                NamedDigest {
                    name: path2.to_owned(),
                    digest: digest2.clone(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let res = BatchUpdateBlobsResponse {
            responses: vec![
                // Reply out of order
                batch_update_blobs_response::Response {
                    digest: Some(tdigest_to(&digest2)),
                    status: Some(Status::default()),
                },
                batch_update_blobs_response::Response {
                    digest: Some(tdigest_to(&digest1)),
                    status: Some(Status::default()),
                },
            ],
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            10000,
            None,
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                let digest2 = digest2.clone();
                async move {
                    assert_eq!(req.requests.len(), 2);
                    assert_eq!(req.requests[0].digest, Some(tdigest_to(&digest1)));
                    assert_eq!(req.requests[0].data, b"aaa");
                    assert_eq!(req.requests[1].digest, Some(tdigest_to(&digest2)));
                    assert_eq!(req.requests[1].data, b"bbb");
                    Ok(res)
                }
            },
            |_req| async { panic!("A Bytestream upload should not be triggered") },
        )
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_batch_download_zstd() -> anyhow::Result<()> {
        // The server returns a zstd-compressed blob; we advertise zstd and decompress it.
        let blob = vec![9u8; 500];
        let digest = digest_for_test_data(&blob);

        let mut compressed = vec![];
        ZstdEncoder::new(Cursor::new(blob.clone()))
            .read_to_end(&mut compressed)
            .await
            .unwrap();

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest.clone()]),
            ..Default::default()
        };

        let res = BatchReadBlobsResponse {
            responses: vec![batch_read_blobs_response::Response {
                digest: Some(tdigest_to(&digest)),
                data: compressed.clone(),
                status: Some(Status::default()),
                compressor: compressor::Value::Zstd as i32,
            }],
        };

        let mut opts = test_re_runtime_opts();
        opts.batch_read_zstd = true;

        let expected = blob.clone();
        let d_resp = download_impl(
            &opts,
            &BlobNames::sha256(None),
            req,
            None,
            10000,
            &ActiveTransferRegistry::new(),
            |req| {
                let res = res.clone();
                async move {
                    // We advertised zstd as an acceptable response compressor.
                    assert!(
                        req.acceptable_compressors
                            .contains(&(compressor::Value::Zstd as i32))
                    );
                    Ok(res)
                }
            },
            |_digest| async move { anyhow::Ok(Box::pin(futures::stream::iter(vec![]))) },
            || async {},
        )
        .await?;

        assert_eq!(d_resp.inlined_blobs.unwrap()[0].blob, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_upload_batch_compressed() -> anyhow::Result<()> {
        let blob = vec![1u8; DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD + 1];
        let digest = digest_for_test_data(&blob);

        super::upload_impl(
            &BlobNames::sha256(None),
            UploadRequest {
                inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                    blob: blob.clone(),
                    digest: digest.clone(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            None,
            Some(Compressor::Zstd),
            100000,
            DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD,
            None,
            &ActiveTransferRegistry::new(),
            |req| {
                let digest = digest.clone();
                let blob = blob.clone();
                async move {
                    assert_eq!(req.requests.len(), 1);
                    assert_eq!(req.requests[0].compressor, compressor::Value::Zstd as i32);
                    let decompressed = zstd_decompress_blob(&req.requests[0].data).await?;
                    assert_eq!(decompressed, blob);
                    Ok(BatchUpdateBlobsResponse {
                        responses: vec![batch_update_blobs_response::Response {
                            digest: Some(tdigest_to(&digest)),
                            status: Some(Status::default()),
                        }],
                    })
                }
            },
            |_req| async { panic!("A Bytestream upload should not be triggered") },
        )
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_upload_batch_compression_respects_threshold() -> anyhow::Result<()> {
        let blob = vec![1u8; DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD - 1];
        let digest = digest_for_test_data(&blob);

        super::upload_impl(
            &BlobNames::sha256(None),
            UploadRequest {
                inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                    blob: blob.clone(),
                    digest: digest.clone(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            None,
            Some(Compressor::Zstd),
            100000,
            DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD,
            None,
            &ActiveTransferRegistry::new(),
            |req| {
                let digest = digest.clone();
                let blob = blob.clone();
                async move {
                    assert_eq!(req.requests.len(), 1);
                    assert_eq!(
                        req.requests[0].compressor,
                        compressor::Value::Identity as i32
                    );
                    assert_eq!(req.requests[0].data, blob);
                    Ok(BatchUpdateBlobsResponse {
                        responses: vec![batch_update_blobs_response::Response {
                            digest: Some(tdigest_to(&digest)),
                            status: Some(Status::default()),
                        }],
                    })
                }
            },
            |_req| async { panic!("A Bytestream upload should not be triggered") },
        )
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_upload_large_named() -> anyhow::Result<()> {
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];

        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, "aaa").await?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path2, &blob_data).await?;

        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        };

        let digest2 = TDigest {
            hash: "xl".to_owned(),
            size_in_bytes: 18,
            ..Default::default()
        };

        let req = UploadRequest {
            files_with_digest: Some(vec![
                NamedDigest {
                    name: path1.to_owned(),
                    digest: digest1.clone(),
                    ..Default::default()
                },
                NamedDigest {
                    name: path2.to_owned(),
                    digest: digest2.clone(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let res = BatchUpdateBlobsResponse {
            responses: vec![batch_update_blobs_response::Response {
                digest: Some(tdigest_to(&digest1)),
                status: Some(Status::default()),
            }],
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            10, // kept small to simulate a large file upload
            None,
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                async move {
                    assert_eq!(req.requests.len(), 1);
                    assert_eq!(req.requests[0].digest, Some(tdigest_to(&digest1)));
                    assert_eq!(req.requests[0].data, b"aaa");
                    Ok(res)
                }
            },
            |write_reqs| {
                let blob_data = blob_data.clone();
                async move {
                    let write_reqs: Vec<_> = write_reqs.collect().await;
                    assert_eq!(write_reqs.len(), 2);
                    assert_eq!(write_reqs[0].write_offset, 0);
                    assert!(!write_reqs[0].finish_write);
                    assert_eq!(write_reqs[0].data, blob_data[..10]);
                    assert_eq!(write_reqs[1].write_offset, 10);
                    assert!(write_reqs[1].finish_write);
                    assert_eq!(write_reqs[1].data, blob_data[10..]);
                    anyhow::Ok(WriteResponse { committed_size: 18 })
                }
            },
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_upload_early_success() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("path");
        let path = path.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path, vec![1; 18]).await?;

        let req = UploadRequest {
            files_with_digest: Some(vec![NamedDigest {
                name: path.to_owned(),
                digest: TDigest {
                    hash: "xl".to_owned(),
                    size_in_bytes: 18,
                    ..Default::default()
                },
                ..Default::default()
            }]),
            ..Default::default()
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            10,
            None,
            |_req| async { panic!("Not called") },
            |mut write_reqs| async move {
                write_reqs.next().await.unwrap();
                anyhow::Ok(WriteResponse { committed_size: 18 })
            },
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_bytestream_write_read_error_mid_stream() -> anyhow::Result<()> {
        let chunks: Vec<io::Result<prost::bytes::Bytes>> = vec![
            Ok(prost::bytes::Bytes::from(vec![1; 25])),
            Err(io::Error::other("read failed")),
        ];
        let reader = StreamReader::new(futures::stream::iter(chunks));

        let resp = bytestream_write(
            "name".to_owned(),
            25,
            Box::pin(reader),
            10,
            None,
            |write_reqs| async move {
                let write_reqs: Vec<_> = write_reqs.collect().await;
                assert_eq!(write_reqs.len(), 2);
                assert_eq!(write_reqs[0].write_offset, 0);
                assert_eq!(write_reqs[1].write_offset, 10);
                assert!(write_reqs.iter().all(|r| !r.finish_write));
                anyhow::Ok(WriteResponse { committed_size: -1 })
            },
        )
        .await;

        let err = resp.unwrap_err();
        assert!(err.root_cause().to_string().contains("read failed"));
        Ok(())
    }

    #[tokio::test]
    async fn test_upload_large_inlined() -> anyhow::Result<()> {
        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        };
        let blob_data1 = b"aaa".to_vec();

        let digest2 = TDigest {
            hash: "xl".to_owned(),
            size_in_bytes: 18,
            ..Default::default()
        };
        let blob_data2 = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];

        let req = UploadRequest {
            inlined_blobs_with_digest: Some(vec![
                InlinedBlobWithDigest {
                    blob: blob_data2.clone(),
                    digest: digest2.clone(),
                    ..Default::default()
                },
                InlinedBlobWithDigest {
                    blob: blob_data1.clone(),
                    digest: digest1.clone(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let res = BatchUpdateBlobsResponse {
            responses: vec![batch_update_blobs_response::Response {
                digest: Some(tdigest_to(&digest1)),
                status: Some(Status::default()),
            }],
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            10, // kept small to simulate a large inlined upload
            None,
            |req| {
                let res = res.clone();
                let digest1 = digest1.clone();
                let blob_data1 = blob_data1.clone();
                async move {
                    assert_eq!(req.requests.len(), 1);
                    assert_eq!(req.requests[0].digest, Some(tdigest_to(&digest1)));
                    assert_eq!(req.requests[0].data, blob_data1);
                    Ok(res)
                }
            },
            |write_reqs| {
                let blob_data2 = blob_data2.clone();
                async move {
                    let write_reqs: Vec<_> = write_reqs.collect().await;
                    assert_eq!(write_reqs.len(), 2);
                    assert_eq!(write_reqs[0].write_offset, 0);
                    assert!(!write_reqs[0].finish_write);
                    assert_eq!(write_reqs[0].data, blob_data2[..10]);
                    assert_eq!(write_reqs[1].write_offset, 10);
                    assert!(write_reqs[1].finish_write);
                    assert_eq!(write_reqs[1].data, blob_data2[10..]);
                    anyhow::Ok(WriteResponse { committed_size: 18 })
                }
            },
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_upload_invalid_committed_size() -> anyhow::Result<()> {
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];

        let work = tempfile::tempdir()?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path2, &blob_data).await?;

        let digest2 = TDigest {
            hash: "xl".to_owned(),
            size_in_bytes: 18,
            ..Default::default()
        };

        let req = UploadRequest {
            files_with_digest: Some(vec![NamedDigest {
                name: path2.to_owned(),
                digest: digest2.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let resp: Result<UploadResponse, anyhow::Error> = upload_impl(
            &BlobNames::sha256(None), // TODO
            req,
            None,
            10,
            None,
            |_req| async move {
                panic!("This should not be called as there are no blobs to upload in batch");
            },
            |write_reqs| async move {
                write_reqs.collect::<Vec<_>>().await;
                // Not the right size
                anyhow::Ok(WriteResponse { committed_size: 10 })
            },
        )
        .await;

        let err: anyhow::Error = resp.unwrap_err();
        // can't compare the full message because tempfile is used
        assert!(
            err.root_cause()
                .to_string()
                .contains("invalid committed_size")
        );

        Ok(())
    }

    #[test]
    fn grpc_retry_preserves_transient_transport_recovery() {
        for kind in [
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::TimedOut,
        ] {
            let err = anyhow::Error::from(io::Error::from(kind)).context("request failed");
            assert!(is_retryable_grpc_error(&err));
            assert!(is_broken_connection_error(&err));
        }

        let err = anyhow::Error::from(tonic::Status::cancelled("request cancelled"));
        assert!(is_retryable_grpc_error(&err));
        let err = anyhow::Error::from(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(!is_retryable_grpc_error(&err));
    }

    #[tokio::test]
    async fn test_upload_exact() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, "aaabbb").await?;

        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 6,
            ..Default::default()
        };

        let digest2 = TDigest {
            hash: "bb".to_owned(),
            size_in_bytes: 6,
            ..Default::default()
        };
        let blob_data2 = vec![1, 2, 3, 4, 5, 6];

        let req = UploadRequest {
            files_with_digest: Some(vec![NamedDigest {
                name: path1.to_owned(),
                digest: digest1.clone(),
                ..Default::default()
            }]),
            inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                blob: blob_data2.clone(),
                digest: digest2.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            3,
            None,
            |_req| async move {
                panic!("Not called");
            },
            |write_reqs| async move {
                let write_reqs: Vec<_> = write_reqs.collect().await;
                assert_eq!(write_reqs.len(), 2);
                assert!(write_reqs[1].finish_write);
                anyhow::Ok(WriteResponse { committed_size: 6 })
            },
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_upload_empty() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, "").await?;

        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 0,
            ..Default::default()
        };

        for compressor in [
            None,
            Some(Compressor::Deflate),
            Some(Compressor::Brotli),
            Some(Compressor::Zstd),
        ] {
            assert!(
                upload_impl(
                    &BlobNames::sha256(None),
                    UploadRequest {
                        files_with_digest: Some(vec![NamedDigest {
                            name: path1.to_owned(),
                            digest: digest1.clone(),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                    compressor,
                    0, // max_total_batch_size=0 forces bytestream API
                    None,
                    |_req| async move {
                        panic!("Not called");
                    },
                    |_write_reqs| async move {
                        panic!("Not called");
                    },
                )
                .await
                .is_ok()
            );

            assert!(
                upload_impl(
                    &BlobNames::sha256(None),
                    UploadRequest {
                        files_with_digest: Some(vec![NamedDigest {
                            name: path1.to_owned(),
                            digest: digest1.clone(),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                    compressor,
                    1024, // forces the batch API
                    None,
                    |_req| async move {
                        panic!("Not called");
                    },
                    |_write_reqs| async move {
                        panic!("Not called");
                    },
                )
                .await
                .is_ok()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_upload_resource_name() -> anyhow::Result<()> {
        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        };
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, "aaa").await?;

        let req = UploadRequest {
            inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                digest: digest1.clone(),
                blob: b"aaa".to_vec(),
                ..Default::default()
            }]),
            files_with_digest: Some(vec![NamedDigest {
                name: path1.to_owned(),
                digest: digest1.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        upload_impl(
            &BlobNames::sha256(Some("instance")),
            req,
            None,
            1,
            None,
            |_req| async move {
                panic!("Not called");
            },
            |write_reqs| async move {
                let write_reqs: Vec<_> = write_reqs.collect().await;
                assert!(write_reqs[0].resource_name.starts_with("instance/uploads/"));
                assert!(write_reqs[0].resource_name.ends_with("/blobs/aa/3"));
                anyhow::Ok(WriteResponse { committed_size: 3 })
            },
        )
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_upload_resource_name_compressed() -> anyhow::Result<()> {
        let digest1 = TDigest {
            hash: "aa".to_owned(),
            size_in_bytes: 3,
            ..Default::default()
        };
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, "aaa").await?;

        let req = UploadRequest {
            inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
                digest: digest1.clone(),
                blob: b"aaa".to_vec(),
                ..Default::default()
            }]),
            files_with_digest: Some(vec![NamedDigest {
                name: path1.to_owned(),
                digest: digest1.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        super::upload_impl(
            &BlobNames::sha256(Some("instance")),
            req,
            Some(Compressor::Zstd),
            None,
            1,
            0,
            None,
            &ActiveTransferRegistry::new(),
            |_req| async move {
                panic!("Not called");
            },
            |write_reqs| async move {
                let write_reqs: Vec<_> = write_reqs.collect().await;
                assert!(write_reqs[0].resource_name.starts_with("instance/uploads/"));
                assert!(
                    write_reqs[0]
                        .resource_name
                        .ends_with("/compressed-blobs/zstd/aa/3")
                );
                anyhow::Ok(WriteResponse { committed_size: -1 })
            },
        )
        .await?;

        Ok(())
    }

    fn retry_info_tonic_status(code: tonic::Code, retry_delay: Duration) -> tonic::Status {
        let mut retry_info = Vec::new();
        RetryInfoDetail {
            retry_delay: Some(prost_types::Duration {
                seconds: retry_delay.as_secs() as i64,
                nanos: retry_delay.subsec_nanos() as i32,
            }),
        }
        .encode(&mut retry_info)
        .unwrap();

        let mut details = Vec::new();
        Status {
            code: tcode_from_grpc_code(code).0,
            message: "retry later".to_owned(),
            details: vec![prost_types::Any {
                type_url: RETRY_INFO_TYPE_URL.to_owned(),
                value: retry_info,
            }],
        }
        .encode(&mut details)
        .unwrap();

        tonic::Status::with_details(code, "retry later", details.into())
    }

    #[tokio::test]
    async fn retry_grpc_request_retries_retry_info_status() {
        let attempts = AtomicU16::new(0);
        retry_grpc_request(1, Duration::from_millis(1), || async {
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                Err(anyhow::Error::from(retry_info_tonic_status(
                    tonic::Code::FailedPrecondition,
                    Duration::from_millis(1),
                )))
            } else {
                Ok(())
            }
        })
        .await
        .unwrap();

        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_substitute_env_vars() {
        let getter = |s: &str| match s {
            "FOO" => Ok("foo_value".to_owned()),
            "BAR" => Ok("bar_value".to_owned()),
            "BAZ" => Err(VarError::NotPresent),
            _ => panic!("Unexpected"),
        };

        assert_eq!(
            substitute_env_vars_impl("$FOO", getter).unwrap(),
            "foo_value"
        );
        assert_eq!(
            substitute_env_vars_impl("$FOO$BAR", getter).unwrap(),
            "foo_valuebar_value"
        );
        assert_eq!(
            substitute_env_vars_impl("some$FOO.bar", getter).unwrap(),
            "somefoo_value.bar"
        );
        assert_eq!(substitute_env_vars_impl("foo", getter).unwrap(), "foo");
        assert_eq!(substitute_env_vars_impl("FOO", getter).unwrap(), "FOO");
        assert!(substitute_env_vars_impl("$FOO$BAZ", getter).is_err());
    }

    #[test]
    fn test_validate_batch_read_blobs_response_checks_digests() -> anyhow::Result<()> {
        let digest1 = tdigest_to(&test_digest("aa", 1));
        let digest2 = tdigest_to(&test_digest("bb", 2));

        validate_batch_read_blobs_response_digests(
            &[digest1.clone(), digest2.clone()],
            &BatchReadBlobsResponse {
                responses: vec![
                    batch_read_blobs_response::Response {
                        digest: Some(digest2.clone()),
                        status: Some(Status::default()),
                        data: Vec::new(),
                        ..Default::default()
                    },
                    batch_read_blobs_response::Response {
                        digest: Some(digest1.clone()),
                        status: Some(Status::default()),
                        data: Vec::new(),
                        ..Default::default()
                    },
                ],
            },
        )?;

        let missing = validate_batch_read_blobs_response_digests(
            &[digest1.clone(), digest2.clone()],
            &BatchReadBlobsResponse {
                responses: vec![batch_read_blobs_response::Response {
                    digest: Some(digest1.clone()),
                    status: Some(Status::default()),
                    data: Vec::new(),
                    ..Default::default()
                }],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("missing digest"));

        let unexpected = validate_batch_read_blobs_response_digests(
            &[digest1],
            &BatchReadBlobsResponse {
                responses: vec![batch_read_blobs_response::Response {
                    digest: Some(digest2),
                    status: Some(Status::default()),
                    data: Vec::new(),
                    ..Default::default()
                }],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(unexpected.contains("unexpected digest"));

        Ok(())
    }

    #[test]
    fn test_validate_find_missing_blobs_response_checks_digests() -> anyhow::Result<()> {
        let digest1 = tdigest_to(&test_digest("aa", 1));
        let digest2 = tdigest_to(&test_digest("bb", 2));

        validate_find_missing_blobs_response_digests(
            &[digest1.clone(), digest2.clone()],
            &FindMissingBlobsResponse {
                missing_blob_digests: vec![digest2.clone()],
            },
        )?;

        validate_find_missing_blobs_response_digests(
            &[digest1.clone(), digest2.clone()],
            &FindMissingBlobsResponse {
                missing_blob_digests: Vec::new(),
            },
        )?;

        let unexpected = validate_find_missing_blobs_response_digests(
            &[digest1],
            &FindMissingBlobsResponse {
                missing_blob_digests: vec![digest2.clone()],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(unexpected.contains("unexpected digest"));

        let duplicate = validate_find_missing_blobs_response_digests(
            std::slice::from_ref(&digest2),
            &FindMissingBlobsResponse {
                missing_blob_digests: vec![digest2.clone(), digest2.clone()],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(duplicate.contains("unexpected digest"));

        Ok(())
    }

    #[tokio::test]
    async fn test_bytestream_write_rejects_data_that_does_not_match_the_digest() {
        let data = vec![1u8; 25];
        let digest = TDigest {
            hash: hex::encode(Sha256::digest(vec![2u8; 25])),
            size_in_bytes: 25,
            ..Default::default()
        };
        let validator = UploadValidator::new(digest, None).unwrap();

        let err = bytestream_write(
            "name".to_owned(),
            25,
            Box::pin(Cursor::new(data)),
            10,
            Some(validator),
            |write_reqs| async move {
                let write_reqs: Vec<_> = write_reqs.collect().await;
                assert!(write_reqs.iter().all(|r| !r.finish_write));
                anyhow::Ok(WriteResponse { committed_size: -1 })
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("ash"), "{err:#}");
    }

    #[tokio::test]
    async fn test_download_large_inlined_resumes_bystream_after_error() -> anyhow::Result<()> {
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];
        let digest = &digest_for_test_data(&blob_data);

        let req = DownloadRequest {
            inlined_digests: Some(vec![digest.clone()]),
            ..Default::default()
        };

        let mut opts = test_re_runtime_opts();
        opts.retries = 1;
        opts.retry_max_delay_ms = 1;
        let attempts = AtomicU16::new(0);
        let reconnects = AtomicU16::new(0);
        let res = download_impl(
            &opts,
            &BlobNames::sha256(None),
            req,
            None,
            10,
            &ActiveTransferRegistry::new(),
            |_req| async { Ok(BatchReadBlobsResponse { responses: vec![] }) },
            |req| {
                let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                let digest = digest.clone();
                let blob_data = blob_data.clone();
                async move {
                    assert_eq!(req.resource_name, format!("blobs/{}/18", digest.hash));
                    let responses = if attempt == 0 {
                        assert_eq!(req.read_offset, 0);
                        vec![
                            Ok(ReadResponse {
                                data: blob_data[..10].to_vec(),
                            }),
                            Err(tonic::Status::unavailable(
                                "transport error: connection reset",
                            )),
                        ]
                    } else {
                        assert_eq!(req.read_offset, 10);
                        vec![Ok(ReadResponse {
                            data: blob_data[10..].to_vec(),
                        })]
                    };
                    anyhow::Ok(Box::pin(futures::stream::iter(responses)))
                }
            },
            || {
                reconnects.fetch_add(1, Ordering::Relaxed);
                async {}
            },
        )
        .await?;

        let inlined_blobs = res.inlined_blobs.unwrap();
        assert_eq!(inlined_blobs[0].blob, blob_data);
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert_eq!(reconnects.load(Ordering::Relaxed), 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_download_large_named_dedupes_concurrent_bytestream() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;

        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;

        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];
        let blob_data_ref = blob_data.as_slice();
        let digest = digest_for_test_data(&blob_data);
        let digest_hash = digest.hash.as_str();
        let reads = AtomicU16::new(0);

        let req = DownloadRequest {
            file_digests: Some(vec![
                NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path1.to_owned(),
                        digest: digest.clone(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                NamedDigestWithPermissions {
                    named_digest: NamedDigest {
                        name: path2.to_owned(),
                        digest: digest.clone(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        download_impl(
            &test_re_runtime_opts(),
            &BlobNames::sha256(None),
            req,
            None,
            10,
            &ActiveTransferRegistry::new(),
            |_req| async { Ok(BatchReadBlobsResponse { responses: vec![] }) },
            |req| {
                reads.fetch_add(1, Ordering::Relaxed);
                async move {
                    tokio::task::yield_now().await;
                    assert_eq!(req.resource_name, format!("blobs/{digest_hash}/18"));
                    anyhow::Ok(Box::pin(futures::stream::iter(vec![Ok(ReadResponse {
                        data: blob_data_ref.to_vec(),
                    })])))
                }
            },
            || async {},
        )
        .await?;

        assert_eq!(tokio::fs::read(&path1).await?, blob_data);
        assert_eq!(tokio::fs::read(&path2).await?, blob_data);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_download_large_inlined_dedupes_concurrent_bytestream() -> anyhow::Result<()> {
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];
        let blob_data_ref = blob_data.as_slice();
        let digest = digest_for_test_data(&blob_data);
        let digest_hash = digest.hash.as_str();
        let reads = AtomicU16::new(0);
        let active_downloads = ActiveTransferRegistry::new();
        let opts = test_re_runtime_opts();

        let names = BlobNames::sha256(None);
        let download = || {
            download_impl(
                &opts,
                &names,
                DownloadRequest {
                    inlined_digests: Some(vec![digest.clone()]),
                    ..Default::default()
                },
                None,
                10,
                &active_downloads,
                |_req| async { Ok(BatchReadBlobsResponse { responses: vec![] }) },
                |req| {
                    reads.fetch_add(1, Ordering::Relaxed);
                    async move {
                        tokio::task::yield_now().await;
                        assert_eq!(req.resource_name, format!("blobs/{digest_hash}/18"));
                        anyhow::Ok(Box::pin(futures::stream::iter(vec![Ok(ReadResponse {
                            data: blob_data_ref.to_vec(),
                        })])))
                    }
                },
                || async {},
            )
        };

        let (res1, res2) = tokio::try_join!(download(), download())?;

        assert_eq!(res1.inlined_blobs.unwrap()[0].blob, blob_data);
        assert_eq!(res2.inlined_blobs.unwrap()[0].blob, blob_data);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_upload_large_named_dedupes_concurrent_bytestream() -> anyhow::Result<()> {
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];
        let blob_data_ref = blob_data.as_slice();
        let digest = digest_for_test_data(&blob_data);
        let writes = AtomicU16::new(0);

        let work = tempfile::tempdir()?;
        let path1 = work.path().join("path1");
        let path1 = path1.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path1, &blob_data).await?;

        let path2 = work.path().join("path2");
        let path2 = path2.to_str().context("tempdir is not utf8")?;
        tokio::fs::write(path2, &blob_data).await?;

        let req = UploadRequest {
            files_with_digest: Some(vec![
                NamedDigest {
                    name: path1.to_owned(),
                    digest: digest.clone(),
                    ..Default::default()
                },
                NamedDigest {
                    name: path2.to_owned(),
                    digest: digest.clone(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            10,
            None,
            |_req| async { panic!("A BatchUpdateBlobs upload should not be triggered") },
            |write_reqs| {
                writes.fetch_add(1, Ordering::Relaxed);
                async move {
                    tokio::task::yield_now().await;
                    let write_reqs: Vec<_> = write_reqs.collect().await;
                    let uploaded = write_reqs
                        .iter()
                        .flat_map(|req| req.data.iter().copied())
                        .collect::<Vec<_>>();
                    assert_eq!(uploaded.as_slice(), blob_data_ref);
                    anyhow::Ok(WriteResponse {
                        committed_size: blob_data_ref.len() as i64,
                    })
                }
            },
        )
        .await?;

        assert_eq!(writes.load(Ordering::Relaxed), 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_upload_large_inlined_dedupes_concurrent_bytestream() -> anyhow::Result<()> {
        let blob_data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
        ];
        let blob_data_ref = blob_data.as_slice();
        let digest = digest_for_test_data(&blob_data);
        let writes = AtomicU16::new(0);

        let req = UploadRequest {
            inlined_blobs_with_digest: Some(vec![
                InlinedBlobWithDigest {
                    blob: blob_data.clone(),
                    digest: digest.clone(),
                    ..Default::default()
                },
                InlinedBlobWithDigest {
                    blob: blob_data.clone(),
                    digest: digest.clone(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        upload_impl(
            &BlobNames::sha256(None),
            req,
            None,
            10,
            None,
            |_req| async { panic!("A BatchUpdateBlobs upload should not be triggered") },
            |write_reqs| {
                writes.fetch_add(1, Ordering::Relaxed);
                async move {
                    tokio::task::yield_now().await;
                    let write_reqs: Vec<_> = write_reqs.collect().await;
                    let uploaded = write_reqs
                        .iter()
                        .flat_map(|req| req.data.iter().copied())
                        .collect::<Vec<_>>();
                    assert_eq!(uploaded.as_slice(), blob_data_ref);
                    anyhow::Ok(WriteResponse {
                        committed_size: blob_data_ref.len() as i64,
                    })
                }
            },
        )
        .await?;

        assert_eq!(writes.load(Ordering::Relaxed), 1);

        Ok(())
    }

    #[test]
    fn test_chunking_function_conversion() {
        assert_eq!(
            chunking_function_to_grpc(TChunkingFunction::Unknown),
            chunking_function::Value::Unknown as i32
        );
        assert_eq!(
            chunking_function_to_grpc(TChunkingFunction::FastCdc2020),
            chunking_function::Value::FastCdc2020 as i32
        );
        assert_eq!(
            chunking_function_to_grpc(TChunkingFunction::RepMaxCdc),
            chunking_function::Value::RepMaxCdc as i32
        );

        assert_eq!(
            chunking_function_from_grpc(chunking_function::Value::FastCdc2020 as i32),
            TChunkingFunction::FastCdc2020
        );
        assert_eq!(
            chunking_function_from_grpc(chunking_function::Value::RepMaxCdc as i32),
            TChunkingFunction::RepMaxCdc
        );
        assert_eq!(
            chunking_function_from_grpc(i32::MAX),
            TChunkingFunction::Unknown
        );
    }

    #[test]
    fn test_fast_cdc_2020_config_from_capabilities() {
        let none = fast_cdc_2020_config_from_capabilities(Some(&CacheCapabilities::default()));
        assert_eq!(none, None);

        let config = fast_cdc_2020_config_from_capabilities(Some(&CacheCapabilities {
            fast_cdc_2020_params: Some(FastCdc2020Params {
                avg_chunk_size_bytes: 256 * 1024,
                seed: 7,
            }),
            ..Default::default()
        }));
        assert_eq!(
            config,
            Some(FastCdc2020Config {
                avg_chunk_size_bytes: 256 * 1024,
                seed: 7,
            })
        );
        let config = config.unwrap();
        assert_eq!(config.min_chunk_size_bytes(), 64 * 1024);
        assert_eq!(config.max_chunk_size_bytes(), 1024 * 1024);
        assert_eq!(config.chunking_threshold_bytes(), 1024 * 1024);
        assert_eq!(config.chunking_function(), TChunkingFunction::FastCdc2020);
        assert_eq!(
            config.normalization_level(),
            fastcdc::v2020::Normalization::Level2
        );
        assert_eq!(config.seed, 7);

        let invalid_avg = fast_cdc_2020_config_from_capabilities(Some(&CacheCapabilities {
            fast_cdc_2020_params: Some(FastCdc2020Params {
                avg_chunk_size_bytes: 17,
                seed: 9,
            }),
            ..Default::default()
        }));
        assert_eq!(
            invalid_avg,
            Some(FastCdc2020Config {
                avg_chunk_size_bytes: DEFAULT_FAST_CDC_2020_AVG_CHUNK_SIZE,
                seed: 9,
            })
        );
    }

    fn test_re_capabilities() -> RECapabilities {
        RECapabilities {
            max_total_batch_size: DEFAULT_MAX_TOTAL_BATCH_SIZE,
            max_cas_blob_size_bytes: None,
            supported_compressors: Vec::new(),
            supported_batch_update_compressors: Vec::new(),
            execution_priority_ranges: Vec::new(),
            action_cache_update_enabled: None,
            execution_enabled: Some(true),
            blob_split_supported: false,
            blob_splice_supported: false,
            fast_cdc_2020: None,
        }
    }

    #[test]
    fn test_preferred_split_blob_chunking_function() {
        let mut capabilities = test_re_capabilities();
        assert_eq!(
            preferred_split_blob_chunking_function(&capabilities, TChunkingFunction::Unknown),
            TChunkingFunction::Unknown
        );

        capabilities.fast_cdc_2020 = Some(FastCdc2020Config {
            avg_chunk_size_bytes: DEFAULT_FAST_CDC_2020_AVG_CHUNK_SIZE,
            seed: 0,
        });
        assert_eq!(
            preferred_split_blob_chunking_function(&capabilities, TChunkingFunction::Unknown),
            TChunkingFunction::FastCdc2020
        );
        assert_eq!(
            preferred_split_blob_chunking_function(&capabilities, TChunkingFunction::RepMaxCdc),
            TChunkingFunction::RepMaxCdc
        );
    }

    #[test]
    fn test_validate_chunking_function_supported() -> anyhow::Result<()> {
        let mut capabilities = test_re_capabilities();
        validate_chunking_function_supported(&capabilities, TChunkingFunction::Unknown)?;

        let fast_cdc_err =
            validate_chunking_function_supported(&capabilities, TChunkingFunction::FastCdc2020)
                .unwrap_err()
                .to_string();
        assert!(fast_cdc_err.contains("FastCDC 2020"));

        capabilities.fast_cdc_2020 = Some(FastCdc2020Config {
            avg_chunk_size_bytes: DEFAULT_FAST_CDC_2020_AVG_CHUNK_SIZE,
            seed: 0,
        });
        validate_chunking_function_supported(&capabilities, TChunkingFunction::FastCdc2020)?;

        let rep_max_err =
            validate_chunking_function_supported(&capabilities, TChunkingFunction::RepMaxCdc)
                .unwrap_err()
                .to_string();
        assert!(rep_max_err.contains("RepMaxCDC"));

        Ok(())
    }

    #[test]
    fn test_validate_split_splice_supported() {
        assert!(validate_blob_split_supported(true).is_ok());
        assert!(
            validate_blob_split_supported(false)
                .unwrap_err()
                .to_string()
                .contains("SplitBlob")
        );

        assert!(validate_blob_splice_supported(true).is_ok());
        assert!(
            validate_blob_splice_supported(false)
                .unwrap_err()
                .to_string()
                .contains("SpliceBlob")
        );
    }

    #[test]
    fn test_validate_splice_blob_response_digest() -> anyhow::Result<()> {
        let requested = tdigest_to(&test_digest("aa", 1));

        let digest = validate_splice_blob_response_digest(
            &requested,
            GSpliceBlobResponse {
                blob_digest: Some(requested.clone()),
            },
        )?;
        assert_eq!(digest, tdigest_from(requested.clone()));

        let missing = validate_splice_blob_response_digest(
            &requested,
            GSpliceBlobResponse { blob_digest: None },
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("omitted blob digest"));

        let unexpected = validate_splice_blob_response_digest(
            &requested,
            GSpliceBlobResponse {
                blob_digest: Some(tdigest_to(&test_digest("bb", 2))),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(unexpected.contains("unexpected digest"));

        Ok(())
    }

    #[test]
    fn test_validate_split_blob_response() -> anyhow::Result<()> {
        let requested = tdigest_to(&test_digest("aa", 3));
        let chunks = validate_split_blob_response(
            &requested,
            GSplitBlobResponse {
                chunk_digests: vec![
                    tdigest_to(&test_digest("bb", 1)),
                    tdigest_to(&test_digest("cc", 2)),
                ],
                ..Default::default()
            },
        )?;
        assert_eq!(chunks, vec![test_digest("bb", 1), test_digest("cc", 2)]);

        let empty = validate_split_blob_response(
            &requested,
            GSplitBlobResponse {
                chunk_digests: Vec::new(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(empty.contains("no chunks"));

        let wrong_size = validate_split_blob_response(
            &requested,
            GSplitBlobResponse {
                chunk_digests: vec![tdigest_to(&test_digest("bb", 1))],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(wrong_size.contains("sum to 1 bytes"));

        let wrong_hash_length = validate_split_blob_response(
            &requested,
            GSplitBlobResponse {
                chunk_digests: vec![tdigest_to(&test_digest("bbbb", 3))],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(wrong_hash_length.contains("hash length"));

        let negative_size = validate_split_blob_response(
            &requested,
            GSplitBlobResponse {
                chunk_digests: vec![Digest {
                    hash: "bb".to_owned(),
                    size_bytes: -1,
                }],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(negative_size.contains("negative-size"));

        Ok(())
    }

    #[test]
    fn test_validate_splice_blob_request_chunks() -> anyhow::Result<()> {
        let requested = tdigest_to(&test_digest("aa", 3));
        validate_chunk_digests_reconstruct_blob(
            "SpliceBlob request",
            &requested,
            &[
                tdigest_to(&test_digest("bb", 1)),
                tdigest_to(&test_digest("cc", 2)),
            ],
        )?;

        let wrong_size = validate_chunk_digests_reconstruct_blob(
            "SpliceBlob request",
            &requested,
            &[tdigest_to(&test_digest("bb", 1))],
        )
        .unwrap_err()
        .to_string();
        assert!(wrong_size.contains("SpliceBlob request"));

        Ok(())
    }

    #[test]
    fn test_validate_remote_cache_chunking_enabled() -> anyhow::Result<()> {
        let mut capabilities = test_re_capabilities();
        validate_remote_cache_chunking_enabled(false, &capabilities)?;

        let missing_split = validate_remote_cache_chunking_enabled(true, &capabilities)
            .unwrap_err()
            .to_string();
        assert!(missing_split.contains("SplitBlob"));

        capabilities.blob_split_supported = true;
        let missing_splice = validate_remote_cache_chunking_enabled(true, &capabilities)
            .unwrap_err()
            .to_string();
        assert!(missing_splice.contains("SpliceBlob"));

        capabilities.blob_splice_supported = true;
        let missing_fast_cdc = validate_remote_cache_chunking_enabled(true, &capabilities)
            .unwrap_err()
            .to_string();
        assert!(missing_fast_cdc.contains("FastCDC 2020"));

        capabilities.fast_cdc_2020 = Some(FastCdc2020Config {
            avg_chunk_size_bytes: DEFAULT_FAST_CDC_2020_AVG_CHUNK_SIZE,
            seed: 0,
        });
        validate_remote_cache_chunking_enabled(true, &capabilities)?;

        Ok(())
    }

    #[test]
    fn test_chunk_inlined_blob_fast_cdc_2020() -> anyhow::Result<()> {
        let data = (0..10_000)
            .map(|value| (value % 251) as u8)
            .collect::<Vec<_>>();
        let blob = InlinedBlobWithDigest {
            digest: digest_for_test_data(&data),
            blob: data.clone(),
            ..Default::default()
        };
        let config = FastCdc2020Config {
            avg_chunk_size_bytes: 1024,
            seed: 0,
        };

        let chunks =
            chunk_inlined_blob_fast_cdc_2020(&blob, &config, digest_function::Value::Sha256)?;

        assert!(chunks.len() > 1);
        let mut reassembled = Vec::new();
        for chunk in &chunks {
            validate_downloaded_blob(
                &chunk.digest,
                &chunk.blob,
                Some(digest_function::Value::Sha256),
            )?;
            assert!(chunk.digest.size_in_bytes <= config.max_chunk_size_bytes() as i64);
            reassembled.extend_from_slice(&chunk.blob);
        }
        assert_eq!(reassembled, data);

        let chunk_digests = chunks
            .into_iter()
            .map(|chunk| tdigest_to(&chunk.digest))
            .collect::<Vec<_>>();
        validate_chunk_digests_reconstruct_blob(
            "FastCDC test",
            &tdigest_to(&blob.digest),
            &chunk_digests,
        )?;

        Ok(())
    }

    #[test]
    fn test_chunk_file_fast_cdc_2020() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("blob");
        let data = (0..10_000)
            .map(|value| ((value * 7) % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(&path, &data)?;

        let blob = InlinedBlobWithDigest {
            digest: digest_for_test_data(&data),
            blob: data,
            ..Default::default()
        };
        let config = FastCdc2020Config {
            avg_chunk_size_bytes: 1024,
            seed: 0,
        };
        let inlined_chunks =
            chunk_inlined_blob_fast_cdc_2020(&blob, &config, digest_function::Value::Sha256)?;
        let file_chunks = chunk_file_fast_cdc_2020(
            path.to_str().context("temp path is not utf8")?,
            &config,
            digest_function::Value::Sha256,
        )?;

        assert_eq!(
            inlined_chunks
                .iter()
                .map(|chunk| &chunk.digest)
                .collect::<Vec<_>>(),
            file_chunks
                .iter()
                .map(|chunk| &chunk.digest)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            inlined_chunks
                .iter()
                .map(|chunk| &chunk.blob)
                .collect::<Vec<_>>(),
            file_chunks
                .iter()
                .map(|chunk| &chunk.blob)
                .collect::<Vec<_>>()
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_local_chunk_cache_reads_valid_chunks() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let cache = LocalChunkCache::new(work.path().to_path_buf());
        let data = b"cached chunk".to_vec();
        let digest = digest_for_test_data(&data);

        assert!(
            cache
                .read(&digest, Some(digest_function::Value::Sha256))
                .await?
                .is_none()
        );
        cache
            .write(&digest, &data, Some(digest_function::Value::Sha256))
            .await;

        assert_eq!(
            cache
                .read(&digest, Some(digest_function::Value::Sha256))
                .await?,
            Some(data)
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_local_chunk_cache_ignores_corrupt_chunks() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let cache = LocalChunkCache::new(work.path().to_path_buf());
        let data = b"cached chunk".to_vec();
        let digest = digest_for_test_data(&data);

        cache
            .write(&digest, &data, Some(digest_function::Value::Sha256))
            .await;
        let path = cache.path_for(&digest).context("expected cache path")?;
        tokio::fs::write(&path, b"bad").await?;

        assert!(
            cache
                .read(&digest, Some(digest_function::Value::Sha256))
                .await?
                .is_none()
        );
        assert!(!path.exists());

        Ok(())
    }

    #[test]
    fn test_local_chunk_cache_rejects_non_hex_paths() {
        let cache = LocalChunkCache::new(PathBuf::from("cache"));
        let digest = TDigest {
            hash: "../not-a-digest".to_owned(),
            size_in_bytes: 1,
            ..Default::default()
        };

        assert!(cache.path_for(&digest).is_none());
    }
}

#[tokio::test]
async fn test_upload_compressed() -> anyhow::Result<()> {
    let blob_data = vec![1; 10 * 1024 * 1024];
    let digest1 = TDigest {
        hash: "aa".to_owned(),
        size_in_bytes: blob_data.len() as i64,
        ..Default::default()
    };

    let req = UploadRequest {
        inlined_blobs_with_digest: Some(vec![InlinedBlobWithDigest {
            digest: digest1.clone(),
            blob: blob_data.clone(),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let blob_data_ref = &blob_data;
    upload_impl(
        &BlobNames::sha256(Some("instance")),
        req,
        Some(Compressor::Zstd),
        None,
        1,
        DEFAULT_REMOTE_CACHE_COMPRESSION_THRESHOLD,
        None,
        &ActiveTransferRegistry::new(),
        |_req| async move {
            panic!("Not called");
        },
        {
            |write_reqs| async move {
                let write_reqs: Vec<_> = write_reqs.collect().await;
                let compressed_data: Vec<u8> =
                    write_reqs.iter().flat_map(|wr| wr.data.clone()).collect();
                let mut data = vec![];
                ZstdDecoder::new(Cursor::new(compressed_data))
                    .read_to_end(&mut data)
                    .await
                    .unwrap();
                assert_eq!(&data, blob_data_ref);
                anyhow::Ok(WriteResponse { committed_size: -1 })
            }
        },
    )
    .await?;

    Ok(())
}

#[tokio::test]
async fn test_download_compressed() -> anyhow::Result<()> {
    let blob_data = vec![1; 1024];

    let mut compressed_data = vec![];
    ZstdEncoder::new(Cursor::new(blob_data.clone()))
        .read_to_end(&mut compressed_data)
        .await
        .unwrap();

    let d_resp = download_impl(
        &tests::test_re_runtime_opts(),
        &BlobNames::sha256(None),
        DownloadRequest {
            inlined_digests: Some(vec![TDigest {
                hash: hex::encode(Sha256::digest(&blob_data)),
                size_in_bytes: blob_data.len() as i64,
                ..Default::default()
            }]),
            file_digests: None,
            ..Default::default()
        },
        Some(Compressor::Zstd),
        10,
        &ActiveTransferRegistry::new(),
        |_req| async { panic!("not called") },
        |_req| {
            let compressed_data = compressed_data.clone();
            async move {
                let responses = compressed_data
                    .chunks(10)
                    .map(|d| Result::Ok(ReadResponse { data: d.to_vec() }))
                    .collect::<Vec<_>>();
                Ok(Box::pin(futures::stream::iter(responses)))
            }
        },
        || async {},
    )
    .await?;

    assert_eq!(
        d_resp.inlined_blobs.as_ref().unwrap()[0].blob.len(),
        blob_data.len()
    );
    assert_eq!(d_resp.inlined_blobs.unwrap()[0].blob, blob_data);
    Ok(())
}
