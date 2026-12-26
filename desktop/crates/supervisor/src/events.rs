use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::time::now_rfc3339;
use crate::types::{EventKind, EventsPage, UnitEvent};

struct EventBusInner {
    capacity: usize,
    next_seq: u64,
    events: VecDeque<UnitEvent>,
    closed: bool,
}

/// Bounded monotonic-sequence event bus for unit lifecycle observations.
///
/// Mirrors legacy `UnitEventBus` while adding explicit evicted-count reporting (`dropped`)
/// and cursor-driven async subscriptions that do not leak memory or spawn per-subscriber tasks.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<Mutex<EventBusInner>>,
    notify: Arc<Notify>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EventBusInner {
                capacity,
                next_seq: 0,
                events: VecDeque::with_capacity(capacity.min(128)),
                closed: false,
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Returns the most recently assigned event sequence number (0 if none emitted yet).
    pub fn current_seq(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    /// Appends an event with a strictly monotonic sequence number and wakes waiters.
    pub fn publish(
        &self,
        unit_id: impl Into<String>,
        tool_id: impl Into<String>,
        event_type: EventKind,
        payload: Value,
    ) -> UnitEvent {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_seq += 1;
        let event = UnitEvent {
            seq: guard.next_seq,
            unit_id: unit_id.into(),
            tool_id: tool_id.into(),
            event_type,
            time: now_rfc3339(),
            payload,
        };
        if guard.capacity > 0 {
            if guard.events.len() == guard.capacity {
                guard.events.pop_front();
            }
            guard.events.push_back(event.clone());
        }
        drop(guard);
        self.notify.notify_waiters();
        event
    }

    /// Returns events with `seq > last_event_seq`, filtered by optional `unit_id` and
    /// `caller_tool_id` scope, plus the number of events evicted since `last_event_seq`.
    pub fn since(
        &self,
        last_event_seq: u64,
        unit_id: Option<&str>,
        caller_tool_id: Option<&str>,
    ) -> EventsPage {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current_seq = guard.next_seq;
        let (events, dropped) = match guard.events.front() {
            Some(oldest) => {
                let expected_first = last_event_seq.saturating_add(1);
                let dropped = oldest.seq.saturating_sub(expected_first);
                let events = guard
                    .events
                    .iter()
                    .filter(|evt| {
                        evt.seq > last_event_seq && matches_filter(evt, unit_id, caller_tool_id)
                    })
                    .cloned()
                    .collect();
                (events, dropped)
            }
            None => {
                let dropped = current_seq.saturating_sub(last_event_seq);
                (Vec::new(), dropped)
            }
        };
        EventsPage {
            events,
            current_seq,
            dropped,
        }
    }

    /// Marks the bus closed so active [`EventSubscription`] streams exit after draining.
    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        drop(guard);
        self.notify.notify_waiters();
    }

    /// Creates a bounded cursor-driven subscription replaying events strictly after `last_event_seq`.
    pub fn subscribe(
        &self,
        last_event_seq: u64,
        unit_id: Option<String>,
        caller_tool_id: Option<String>,
        cancel: CancellationToken,
    ) -> EventSubscription {
        EventSubscription {
            bus: self.clone(),
            cursor: last_event_seq,
            unit_id: unit_id.filter(|s| !s.is_empty()),
            caller_tool_id: caller_tool_id.filter(|s| !s.is_empty()),
            cancel,
            pending: VecDeque::new(),
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }
}

/// Yielded by [`EventSubscription::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventItem {
    Event(UnitEvent),
    /// Events were evicted from the bounded ring before the subscriber caught up.
    Lagged {
        dropped: u64,
    },
}

/// Cursor-driven async event stream that advances past filtered-out events automatically.
pub struct EventSubscription {
    bus: EventBus,
    cursor: u64,
    unit_id: Option<String>,
    caller_tool_id: Option<String>,
    cancel: CancellationToken,
    pending: VecDeque<EventItem>,
}

impl EventSubscription {
    /// Returns the cursor sequence number most recently observed by this subscription.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Awaits the next matching event or lag notification. Returns `None` on cancellation or shutdown.
    pub async fn next(&mut self) -> Option<EventItem> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Some(item);
            }
            if self.cancel.is_cancelled() {
                return None;
            }

            let notified = self.bus.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let page = self.bus.since(
                self.cursor,
                self.unit_id.as_deref(),
                self.caller_tool_id.as_deref(),
            );
            // Advance past filtered-out events too (matches legacy SubscribeUnitEvents).
            self.cursor = self.cursor.max(page.current_seq);

            if page.dropped > 0 {
                for evt in page.events {
                    self.pending.push_back(EventItem::Event(evt));
                }
                return Some(EventItem::Lagged {
                    dropped: page.dropped,
                });
            }
            if !page.events.is_empty() {
                for evt in page.events {
                    self.pending.push_back(EventItem::Event(evt));
                }
                return self.pending.pop_front();
            }
            if self.bus.is_closed() {
                return None;
            }

            tokio::select! {
                _ = self.cancel.cancelled() => return None,
                _ = notified => {}
            }
        }
    }
}

fn matches_filter(evt: &UnitEvent, unit_id: Option<&str>, caller_tool_id: Option<&str>) -> bool {
    if let Some(filter_unit) = unit_id
        && !filter_unit.is_empty()
        && !evt.unit_id.eq_ignore_ascii_case(filter_unit)
    {
        return false;
    }
    if let Some(filter_tool) = caller_tool_id
        && !filter_tool.is_empty()
        && !evt.tool_id.eq_ignore_ascii_case(filter_tool)
    {
        return false;
    }
    true
}
