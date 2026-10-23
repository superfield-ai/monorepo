//! Maps authority-domain outcomes onto gRPC `Status`.
//!
//! The domain (`flowd_authority`) never names tonic. This is the one place
//! the adapter turns a transport-neutral [`flowd_authority::Status`] or
//! [`DurableError`] into the wire error.

use flowd_authority::{Code, DurableError};
use tonic::Status;

/// Convert a domain outcome into a gRPC status. Code and message carry over
/// one-to-one.
pub fn grpc_status(status: flowd_authority::Status) -> Status {
    let code = match status.code() {
        Code::Ok => tonic::Code::Ok,
        Code::Cancelled => tonic::Code::Cancelled,
        Code::Unknown => tonic::Code::Unknown,
        Code::InvalidArgument => tonic::Code::InvalidArgument,
        Code::DeadlineExceeded => tonic::Code::DeadlineExceeded,
        Code::NotFound => tonic::Code::NotFound,
        Code::AlreadyExists => tonic::Code::AlreadyExists,
        Code::PermissionDenied => tonic::Code::PermissionDenied,
        Code::ResourceExhausted => tonic::Code::ResourceExhausted,
        Code::FailedPrecondition => tonic::Code::FailedPrecondition,
        Code::Aborted => tonic::Code::Aborted,
        Code::OutOfRange => tonic::Code::OutOfRange,
        Code::Unimplemented => tonic::Code::Unimplemented,
        Code::Internal => tonic::Code::Internal,
        Code::Unavailable => tonic::Code::Unavailable,
        Code::DataLoss => tonic::Code::DataLoss,
        Code::Unauthenticated => tonic::Code::Unauthenticated,
    };
    Status::new(code, status.message().to_string())
}

/// Convert a durable store error into a gRPC status via the domain's own
/// error-to-outcome mapping.
pub fn grpc_status_from_durable(err: DurableError) -> Status {
    grpc_status(flowd_authority::Status::from(err))
}

/// Convert a request refusal into a gRPC status via the domain mapping.
pub fn grpc_status_from_refusal(refusal: flowd_authority::Refusal) -> Status {
    grpc_status(flowd_authority::Status::from(refusal))
}
