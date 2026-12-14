mod credentials;
mod signer;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(any(test, feature = "testing"))]
pub mod verifier;

#[cfg(feature = "testing")]
pub use aws_credential_types::Credentials;
#[cfg(feature = "testing")]
pub use credentials::TEST_CREDENTIALS;
pub(crate) use credentials::{AwsCredentials, AwsCredentialsTask};
pub(crate) use signer::AwsSigV4Signer;

// no sources: SDK errors can include credentials and request data
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AwsSigV4Error {
    #[error("No AWS credentials are available")]
    CredentialsNotLoaded,
    #[error("The AWS credentials provider is misconfigured")]
    CredentialsConfiguration,
    #[error("The AWS credentials provider timed out")]
    CredentialsTimedOut,
    #[error("Failed to load AWS credentials")]
    CredentialsLoadFailed,
    #[error("The AWS credentials have expired")]
    ExpiredCredentials,
    #[error("The AWS credentials are malformed")]
    InvalidCredentials,
    #[error("The request must have an absolute URI with a host")]
    MissingHost,
    #[error("Signed requests must use HTTPS unless `allow_http` is `true`")]
    HttpNotAllowed,
    #[error("The `host` header doesn't match the request URI")]
    HostMismatch,
    #[error("A header required for AWS SigV4 signing has an invalid value")]
    InvalidRequiredHeader,
    #[error("The subgraph request timeout elapsed before the signed request could be sent")]
    SigningTimedOut,
    #[error("Failed to sign the request with AWS SigV4")]
    Signing,
}
