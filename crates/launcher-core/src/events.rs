//! Typed domain events for installation, download and process lifecycles.
//!
//! Events are plain data — the API facade re-exports them and the UI renders
//! them. Nothing here knows about gpui or any window type.
//!
//! [`EventSink`] is the write side. [`BroadcastEventSink`] is the production
//! implementation used by the API layer: one tokio broadcast channel, many
//! subscribers, lagging subscribers drop old events instead of stalling the
//! producer.

use launcher_utils::{OperationId, Progress};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::ids::{InstallationId, InstanceId};
use crate::manifest::LoaderId;
use crate::state::InstanceState;

/// Common identifiers attached to every event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventContext {
    /// Operation that produced the event.
    pub operation: OperationId,
    /// Instance the event is about, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<InstanceId>,
    /// Installation attempt, when the event belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation: Option<InstallationId>,
}

impl EventContext {
    /// Context for an operation that is not tied to an instance yet.
    pub fn new(operation: OperationId) -> Self {
        Self {
            operation,
            instance: None,
            installation: None,
        }
    }

    /// Bind the context to an instance.
    pub fn with_instance(mut self, instance: InstanceId) -> Self {
        self.instance = Some(instance);
        self
    }

    /// Bind the context to an installation attempt.
    pub fn with_installation(mut self, installation: InstallationId) -> Self {
        self.installation = Some(installation);
        self
    }
}

/// One domain event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    /// An instance directory and manifest were created.
    InstanceCreated {
        /// Common ids.
        context: EventContext,
        /// User-visible name.
        name: String,
    },
    /// An instance was removed.
    InstanceDeleted {
        /// Common ids.
        context: EventContext,
    },
    /// An instance was renamed.
    InstanceRenamed {
        /// Common ids.
        context: EventContext,
        /// New name.
        name: String,
    },
    /// The lifecycle state changed.
    InstanceStateChanged {
        /// Common ids.
        context: EventContext,
        /// Previous state.
        from: InstanceState,
        /// New state.
        to: InstanceState,
    },
    /// Installation planning started.
    InstallationStarted {
        /// Common ids.
        context: EventContext,
        /// Target Minecraft version.
        game_version: String,
        /// Target loader.
        loader: LoaderId,
    },
    /// Game and loader metadata were resolved.
    MetadataResolved {
        /// Common ids.
        context: EventContext,
        /// Resolved Minecraft version.
        game_version: String,
        /// Resolved loader version, when a loader is used.
        loader_version: Option<String>,
    },
    /// A download task started.
    DownloadStarted {
        /// Common ids.
        context: EventContext,
        /// Download task id.
        task_id: String,
        /// Expected size in bytes; zero means unknown.
        total: u64,
    },
    /// A download task made progress.
    DownloadProgress {
        /// Common ids.
        context: EventContext,
        /// Download task id.
        task_id: String,
        /// Bytes done out of the total.
        progress: Progress,
    },
    /// A download task completed and verified.
    DownloadCompleted {
        /// Common ids.
        context: EventContext,
        /// Download task id.
        task_id: String,
        /// Bytes written.
        bytes: u64,
    },
    /// One installation step started.
    InstallationStepStarted {
        /// Common ids.
        context: EventContext,
        /// Step identifier from the plan.
        step: String,
        /// Zero-based position in the plan.
        ordinal: u64,
    },
    /// The installation committed successfully.
    InstallationCompleted {
        /// Common ids.
        context: EventContext,
        /// New live generation.
        generation: u64,
    },
    /// The installation failed.
    InstallationFailed {
        /// Common ids.
        context: EventContext,
        /// User-safe failure summary.
        message: String,
    },
    /// A repair run finished.
    RepairCompleted {
        /// Common ids.
        context: EventContext,
        /// Generation that is live after the repair.
        generation: u64,
    },
    /// The instance is installed and launchable.
    InstanceReady {
        /// Common ids.
        context: EventContext,
        /// Live generation.
        generation: u64,
    },
    /// A game process was spawned.
    ProcessStarted {
        /// Common ids.
        context: EventContext,
        /// Operating-system process id.
        process_id: u32,
    },
    /// A game process exited.
    ProcessExited {
        /// Common ids.
        context: EventContext,
        /// Operating-system process id.
        process_id: u32,
        /// Exit code when the OS reported one.
        exit_code: Option<i32>,
    },
}

/// Consumer side seam; the API crate re-exports this.
pub trait EventSink: Send + Sync {
    /// Publish one event. Implementations must not block the caller.
    fn publish(&self, event: DomainEvent);
}

/// Production sink backed by a tokio broadcast channel.
#[derive(Debug, Clone)]
pub struct BroadcastEventSink {
    sender: broadcast::Sender<DomainEvent>,
}

impl BroadcastEventSink {
    /// Create a sink with room for `capacity` events per subscriber.
    ///
    /// Zero is clamped to one because the broadcast channel rejects a zero
    /// capacity.
    pub fn new(capacity: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Subscribe a new consumer.
    pub fn subscribe(&self) -> broadcast::Receiver<DomainEvent> {
        self.sender.subscribe()
    }

    /// Number of live subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

impl EventSink for BroadcastEventSink {
    fn publish(&self, event: DomainEvent) {
        // no subscribers is a normal state during startup; `send` then errors
        let _ = self.sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_delivers_to_every_subscriber() {
        let sink = BroadcastEventSink::new(8);
        let mut first = sink.subscribe();
        let mut second = sink.subscribe();

        let operation = OperationId::new();
        let event = DomainEvent::InstanceReady {
            context: EventContext::new(operation),
            generation: 3,
        };
        sink.publish(event.clone());

        assert_eq!(first.try_recv().expect("first"), event);
        assert_eq!(second.try_recv().expect("second"), event);
        assert_eq!(sink.subscriber_count(), 2);
    }

    #[test]
    fn publishing_without_subscribers_is_not_an_error() {
        let sink = BroadcastEventSink::new(0);
        sink.publish(DomainEvent::InstanceDeleted {
            context: EventContext::new(OperationId::new()),
        });
        assert_eq!(sink.subscriber_count(), 0);
    }

    #[test]
    fn events_serialize_with_a_type_tag() {
        let event = DomainEvent::DownloadProgress {
            context: EventContext::new(OperationId::new()),
            task_id: "task-1".to_owned(),
            progress: Progress::new(10, 100),
        };
        let json = serde_json::to_string(&event).expect("serialize");
        assert!(json.contains("\"type\":\"download_progress\""));
        assert!(json.contains("\"done\":10"));
        let back: DomainEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, event);
    }
}
