//! The event stream (Go's `handleEvents`, `publishEvent` and
//! `eventStreamWriter`): server-sent events of the lake's changes, each
//! an event name and a value in the format the client asked for.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use superdb::Value;
use superdb::marshal::{Marshal, Marshaler, TypeStyle};
use superdb_client::api;
use superdb_sio::anyio;

use crate::Core;
use crate::request::{Request, Writer, writer_opts};
use crate::srverr::Error;

/// An event: its name and value.
#[derive(Clone)]
pub(crate) struct Event {
    name: String,
    sctx: superdb::Context,
    value: Value,
}

/// Go's `publishEvent`: sends the event to every subscriber.  The value
/// is marshaled with simple type names, as Go's is.
pub(crate) fn publish_event<T: Marshal>(c: &Core, w: &Writer, name: &str, data: &T) {
    let sctx = superdb::Context::new();
    let mut m = Marshaler::new(&sctx);
    m.decorate(TypeStyle::Simple);
    let value = match m.marshal(data) {
        Ok(v) => v,
        Err(e) => {
            w.logger.error(
                "Error marshaling published event",
                &[("error", e.to_string().into())],
            );
            return;
        }
    };
    let ev = Event {
        name: name.into(),
        sctx,
        value,
    };
    let mut subs = c.subscriptions.lock().unwrap();
    subs.retain(|sub| match sub.try_send(ev.clone()) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            // Go blocks a goroutine per event on a subscriber that
            // doesn't keep up, without limit; here the subscriber is
            // dropped, which ends its stream.
            w.logger.warn("Dropping a slow event subscriber", &[]);
            false
        }
    });
}

/// The most events a subscriber can fall behind before it's dropped.
pub(crate) const SUBSCRIBER_BACKLOG: usize = 1024;

/// Go's `eventStreamWriter.writeEvent`.
fn format_event(ev: &Event, format: &str) -> Result<Vec<u8>, superdb_sio::Error> {
    let mut buf = Vec::new();
    {
        let mut w = anyio::new_writer(&ev.sctx, &mut buf, &writer_opts(format))?;
        w.write(&ev.value)?;
        w.close()?;
    }
    let mut out = format!("event: {}\ndata: ", ev.name).into_bytes();
    out.extend_from_slice(&buf);
    out.extend_from_slice(b"\n\n");
    Ok(out)
}

pub(crate) async fn handle_events(c: Arc<Core>, w: Writer, r: Request) -> Response {
    let format = match api::media_type_to_format(&r.header("accept"), "sup") {
        Ok(f) => f,
        Err(e) => return w.error(Error::invalid(e.to_string())),
    };
    if let Err(e) = api::format_to_media_type(&format) {
        return w.error(Error::invalid(e));
    }
    let (tx, rx) = tokio::sync::mpsc::channel(SUBSCRIBER_BACKLOG);
    c.subscriptions.lock().unwrap().push(tx);
    let state = (rx, c.shutdown.subscribe(), format, w.logger.clone());
    let stream =
        futures_util::stream::unfold(state, |(mut rx, mut down, format, logger)| async move {
            loop {
                let ev = tokio::select! {
                    ev = rx.recv() => ev?,
                    _ = down.wait_for(|v| *v) => return None,
                };
                match format_event(&ev, &format) {
                    Ok(b) => {
                        let item = Ok::<_, std::io::Error>(Bytes::from(b));
                        return Some((item, (rx, down, format, logger)));
                    }
                    Err(e) => {
                        logger.warn("Error writing event", &[("error", e.to_string().into())])
                    }
                }
            }
        });
    let mut res = w.response(StatusCode::OK, Body::from_stream(stream));
    res.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/event-stream"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A subscriber that falls too far behind is dropped; one that keeps
    /// up isn't.
    #[test]
    fn slow_subscribers_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(crate::Config {
            root: dir.path().join("lake").display().to_string(),
            ..Default::default()
        })
        .unwrap();
        let w = Writer::new(&c, Default::default(), crate::Logger::default());
        let (slow, _slow_rx) = tokio::sync::mpsc::channel(SUBSCRIBER_BACKLOG);
        let (fast, mut fast_rx) = tokio::sync::mpsc::channel(SUBSCRIBER_BACKLOG);
        c.subscriptions.lock().unwrap().extend([slow, fast]);
        let ev = api::EventTable {
            table_id: Default::default(),
        };
        for _ in 0..SUBSCRIBER_BACKLOG {
            publish_event(&c, &w, "table-update", &ev);
            fast_rx.try_recv().unwrap();
        }
        assert_eq!(c.subscriptions.lock().unwrap().len(), 2);
        publish_event(&c, &w, "table-update", &ev);
        assert_eq!(c.subscriptions.lock().unwrap().len(), 1);
        assert!(fast_rx.try_recv().is_ok());
    }
}
