use super::*;

fn page(ids: &[&str]) -> mp::GroupList {
    mp::GroupList {
        groups: ids
            .iter()
            .map(|id| mp::GroupSummary {
                group: Some(mp::EntityDescriptor {
                    entity: Some(mp::EntityRef {
                        namespace: "hub".into(),
                        entity_id: id.to_string(),
                    }),
                    kind: "group".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect(),
    }
}

/// Hub's `TestListPages`: group IDs keep rising across a listing's pages.
#[test]
fn list_pages() {
    let mut ok = ListPages::default();
    for p in [page(&["a", "b"]), page(&["c"]), page(&[])] {
        ok.add(&p).unwrap();
    }
    for second in [page(&["b", "c"]), page(&["a", "c"])] {
        let mut l = ListPages::default();
        l.add(&page(&["a", "b"])).unwrap();
        assert!(l.add(&second).is_err());
    }
    // As the server checks a next page: after the last group it showed.
    assert!(ListPages::after("ops".into()).add(&page(&["ops"])).is_err());
    ListPages::after("ops".into())
        .add(&page(&["ops2"]))
        .unwrap();
}

/// A listing's token carries the last group ID and the home's token; any
/// other text is refused.
#[test]
fn list_tokens() {
    let t = list_token("team/ops", b"\x00\xffhub");
    let (last, token) = parse_list_token(&t).unwrap();
    assert_eq!(
        (last.as_str(), token.as_slice()),
        ("team/ops", &b"\x00\xffhub"[..])
    );
    for bad in ["", "ops", ".AAAA", "ops.!!", "o p.AAAA"] {
        assert!(parse_list_token(bad).is_err(), "{bad:?}");
    }
    let long = list_token("ops", &[0; groupread::MAX_TOKEN_BYTES + 1]);
    assert!(parse_list_token(&long).is_err());
}

#[test]
fn outcomes() {
    assert_eq!(error_outcome("group_unsupported"), O::Unsupported);
    assert_eq!(error_outcome("home_offline"), O::Offline);
    assert_eq!(error_outcome("relay_unavailable"), O::Offline);
    assert_eq!(error_outcome("group_timeout"), O::TimedOut);
    assert_eq!(error_outcome("group_not_exposed"), O::NotExposed);
    assert_eq!(error_outcome("queue_full"), O::Error);
    assert_eq!(error_outcome("not_found"), O::Error);
}

#[test]
fn a_mention_note_quotes_at_most_8_kib_of_the_post() {
    let body = "é".repeat(10 * 1024);
    let note = mention_note("will", "ops@hub", "hub:abc", &body);
    assert!(note.len() < 9 * 1024, "{}", note.len());
    assert!(note.contains("read the thread for the rest"));
    let short = mention_note("will", "ops@hub", "hub:abc", "look");
    assert!(short.contains("\n\nlook\n\n") && !short.contains("cut here"));
}
