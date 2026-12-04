//! Domain event adapters: publishers (Amazon EventBridge, in-memory test spy) and the SQS
//! consumer harness.

pub mod consumer;
pub mod eventbridge_publisher;
#[cfg(any(test, feature = "test-utils"))]
pub mod spy_publisher;

pub use eventbridge_publisher::EventBridgePublisher;
#[cfg(any(test, feature = "test-utils"))]
pub use spy_publisher::SpyPublisher;
