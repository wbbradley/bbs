//! Find (D130) for the page: other namespaces' records in the launcher. A
//! namespace's answer arrives as encoded msgproto, which the page can't
//! read, so it is decoded here into plain JSON. Cursors are unpadded
//! base64url, passed back unchanged.

use axum::http::StatusCode;
use bbs_core::hub_proto::msgproto_v1 as mp;
use data_encoding::BASE64URL_NOPAD;
use prost::Message as _;
use serde::{Deserialize, Serialize};

use super::ApiError;
use crate::proto;

#[derive(Serialize, Default)]
pub(super) struct Party {
    namespace: String,
    entity_id: String,
    label: String,
}

#[derive(Serialize, Default)]
pub(super) struct Record {
    #[serde(rename = "type")]
    kind: String,
    recorded_at_unix_micros: i64,
    author: Option<Party>,
    recipient: Option<Party>,
    via: Option<Party>,
    native_id: String,
    message_namespace: String,
    message_id: String,
    note: String,
    text: String,
    offset_bytes: u32,
    original_bytes: u32,
    cursor: String,
}

#[derive(Serialize, Default)]
pub(super) struct Namespace {
    namespace: String,
    outcome: i32,
    error_code: String,
    detail: String,
    hits: Vec<Record>,
    more: bool,
}

#[derive(Serialize, Default)]
pub(super) struct Answer {
    namespaces: Vec<Namespace>,
    enrolled_unknown: Vec<String>,
}

#[derive(Serialize, Default)]
pub(super) struct ContextAnswer {
    outcome: i32,
    error_code: String,
    detail: String,
    records: Vec<Record>,
}

#[derive(Deserialize)]
pub(super) struct ContextRequest {
    namespace: String,
    cursor: String,
    #[serde(default)]
    page_size: u32,
}

fn party(p: &Option<mp::FindParticipant>) -> Option<Party> {
    let p = p.as_ref()?;
    let (namespace, entity_id) = p
        .entity
        .as_ref()
        .map(|e| (e.namespace.clone(), e.entity_id.clone()))
        .unwrap_or_default();
    Some(Party {
        namespace,
        entity_id,
        label: p.label.clone(),
    })
}

fn record(r: &mp::FindRecord) -> Record {
    let excerpt = r.excerpt.clone().unwrap_or_default();
    let message = r.message.clone().unwrap_or_default();
    Record {
        kind: r.r#type.clone(),
        recorded_at_unix_micros: r.recorded_at_unix_micros,
        author: party(&r.author),
        recipient: party(&r.recipient),
        via: party(&r.via),
        native_id: r.native_id.clone(),
        message_namespace: message.namespace,
        message_id: message.message_id,
        note: r.note.clone(),
        text: excerpt.text,
        offset_bytes: excerpt.offset_bytes,
        original_bytes: excerpt.original_bytes,
        cursor: BASE64URL_NOPAD.encode(&r.cursor),
    }
}

/// Each namespace's outcome and hits. An answer that can't be decoded is
/// that namespace's error, as `bbs find` reports it.
pub(super) fn answer(resp: &proto::FindResponse) -> Answer {
    let namespaces = resp
        .namespaces
        .iter()
        .map(|n| {
            let r =
                mp::FindResult::decode(n.result.as_slice()).unwrap_or_else(|_| mp::FindResult {
                    error_code: "invalid_message".into(),
                    detail: "this namespace's answer could not be decoded".into(),
                    ..Default::default()
                });
            Namespace {
                namespace: n.namespace.clone(),
                outcome: n.outcome,
                hits: r
                    .hits
                    .iter()
                    .filter_map(|h| h.record.as_ref().map(record))
                    .collect(),
                more: !r.next_page_token.is_empty(),
                error_code: r.error_code,
                detail: r.detail,
            }
        })
        .collect();
    Answer {
        namespaces,
        enrolled_unknown: resp.enrolled_unknown.clone(),
    }
}

/// The records around a hit, oldest first.
pub(super) fn context_answer(resp: &proto::FindContextResponse) -> ContextAnswer {
    let r = mp::FindContextResult::decode(resp.result.as_slice()).unwrap_or_else(|_| {
        mp::FindContextResult {
            error_code: "invalid_message".into(),
            detail: "this namespace's answer could not be decoded".into(),
            ..Default::default()
        }
    });
    ContextAnswer {
        outcome: resp.outcome,
        records: r.records.iter().map(record).collect(),
        error_code: r.error_code,
        detail: r.detail,
    }
}

/// The context request a page's cursor asks for, around the hit.
pub(super) fn context_request(req: ContextRequest) -> Result<proto::FindContextRequest, ApiError> {
    let cursor = BASE64URL_NOPAD
        .decode(req.cursor.trim().as_bytes())
        .ok()
        .filter(|c| !c.is_empty())
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid request: no cursor"))?;
    Ok(proto::FindContextRequest {
        namespace: req.namespace,
        cursor,
        direction: mp::FindDirection::Around as i32,
        page_size: req.page_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_decode_into_plain_records() {
        let hit = mp::FindRecord {
            r#type: "hub.message".into(),
            recorded_at_unix_micros: 7,
            author: Some(mp::FindParticipant {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: "alerts".into(),
                }),
                run_id: None,
                label: "Alerts".into(),
            }),
            recipient: Some(mp::FindParticipant {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: "production-alerts".into(),
                }),
                ..Default::default()
            }),
            message: Some(mp::MessageRef {
                namespace: "hub".into(),
                message_id: "m1".into(),
            }),
            note: "thread reply".into(),
            excerpt: Some(mp::FindExcerpt {
                text: "benign-recurring".into(),
                offset_bytes: 0,
                original_bytes: 40,
            }),
            cursor: vec![1, 2, 3],
            ..Default::default()
        };
        let found = mp::FindResult {
            hits: vec![mp::FindHit {
                matched_terms: vec![0],
                record: Some(hit),
            }],
            next_page_token: b"next".to_vec(),
            ..Default::default()
        };
        let resp = proto::FindResponse {
            namespaces: vec![
                proto::NamespaceFind {
                    namespace: "hub".into(),
                    outcome: proto::FindOutcome::More as i32,
                    result: found.encode_to_vec(),
                },
                proto::NamespaceFind {
                    namespace: "thmtz".into(),
                    outcome: proto::FindOutcome::Offline as i32,
                    result: b"\xff".to_vec(),
                },
            ],
            enrolled_unknown: vec![],
        };
        let json = serde_json::to_value(answer(&resp)).unwrap();
        let hub = &json["namespaces"][0];
        assert_eq!(hub["outcome"], proto::FindOutcome::More as i32);
        assert_eq!(hub["more"], true);
        let h = &hub["hits"][0];
        assert_eq!(h["type"], "hub.message");
        assert_eq!(h["author"]["entity_id"], "alerts");
        assert_eq!(h["recipient"]["entity_id"], "production-alerts");
        assert_eq!(h["via"], serde_json::Value::Null);
        assert_eq!(h["message_id"], "m1");
        assert_eq!(h["text"], "benign-recurring");
        assert_eq!(h["original_bytes"], 40);
        assert_eq!(h["cursor"], BASE64URL_NOPAD.encode(&[1, 2, 3]));
        // An answer that can't be decoded is that namespace's error.
        let thmtz = &json["namespaces"][1];
        assert_eq!(thmtz["error_code"], "invalid_message");
        assert_eq!(thmtz["hits"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn a_context_request_needs_a_cursor() {
        let req = |cursor: &str| ContextRequest {
            namespace: "hub".into(),
            cursor: cursor.into(),
            page_size: 0,
        };
        assert!(context_request(req("")).is_err());
        assert!(context_request(req("not base64!")).is_err());
        let ok = context_request(req(&BASE64URL_NOPAD.encode(b"c"))).unwrap();
        assert_eq!(ok.cursor, b"c");
        assert_eq!(ok.direction, mp::FindDirection::Around as i32);
    }
}
