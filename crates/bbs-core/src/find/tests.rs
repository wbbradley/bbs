use super::*;

fn query() -> mp::FindQuery {
    mp::FindQuery {
        query_id: "q1".into(),
        requester: Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: "thmtz".into(),
                entity_id: "scottbot".into(),
            }),
            run_id: None,
        }),
        namespace: "bbs".into(),
        terms: vec!["#7749".into()],
        deadline_unix_micros: 1,
        ..Default::default()
    }
}

#[test]
fn queries_are_checked_against_hubs_bounds() {
    assert_eq!(check_query(&query()), Ok(()));
    type Mutate = Box<dyn Fn(&mut mp::FindQuery)>;
    let cases: Vec<(&str, Mutate)> = vec![
        ("no terms", Box::new(|q| q.terms.clear())),
        ("empty term", Box::new(|q| q.terms = vec![String::new()])),
        ("long term", Box::new(|q| q.terms = vec!["x".repeat(257)])),
        ("17 terms", Box::new(|q| q.terms = vec!["x".into(); 17])),
        ("page size", Box::new(|q| q.page_size = 51)),
        ("text cap", Box::new(|q| q.max_text_bytes = 8193)),
        (
            "window",
            Box::new(|q| {
                q.since_unix_micros = Some(5);
                q.until_unix_micros = Some(5);
            }),
        ),
        ("token", Box::new(|q| q.page_token = vec![0; 257])),
        ("requester", Box::new(|q| q.requester = None)),
        ("query id", Box::new(|q| q.query_id.clear())),
        ("deadline", Box::new(|q| q.deadline_unix_micros = 0)),
        (
            "participant",
            Box::new(|q| {
                q.participants = vec![mp::EntityRef {
                    namespace: "BBS".into(),
                    entity_id: "x".into(),
                }]
            }),
        ),
    ];
    for (name, mutate) in cases {
        let mut q = query();
        mutate(&mut q);
        assert_eq!(
            check_query(&q).map_err(|f| f.code),
            Err(INVALID_ARGUMENT),
            "{name}"
        );
    }
}

#[test]
fn every_term_must_match_literally_and_all_are_listed() {
    let m = Matcher::all_of(&["a.b*".into(), "IdleInTxn".into()]).unwrap();
    let (terms, at) = m.find_all("x idleintxn then A.B* here").unwrap();
    assert_eq!(terms, [0, 1]);
    assert_eq!(at, 2..11);
    assert!(
        m.find_all("only idleintxn here").is_none(),
        "D131: a missing term means no match"
    );
    assert!(
        m.find_all("aXbb idleintxn").is_none(),
        "a term is never a pattern"
    );
}

#[test]
fn excerpts_cut_on_character_boundaries_around_the_match() {
    let text = format!("{}needle{}", "é".repeat(300), "ü".repeat(300));
    let at = text.find("needle").unwrap();
    let e = excerpt(&text, at, MAX_EXCERPT_BYTES).unwrap();
    assert!(e.text.len() <= MAX_EXCERPT_BYTES && e.text.contains("needle"));
    let start = e.offset_bytes as usize;
    assert_eq!(&text[start..start + e.text.len()], e.text);
    assert_eq!(e.original_bytes as usize, text.len());
    assert!(excerpt(&text, at, 0).is_none());
    // Near the end the window slides back rather than shrinking.
    let e = excerpt("short tail", 6, 400).unwrap();
    assert_eq!((e.text.as_str(), e.offset_bytes), ("short tail", 0));
}

#[test]
fn a_participant_covers_the_entities_under_it() {
    let e = |ns: &str, id: &str| mp::EntityRef {
        namespace: ns.into(),
        entity_id: id.into(),
    };
    assert!(covers(&e("bbs", "will"), &e("bbs", "will")));
    assert!(covers(&e("bbs", "will"), &e("bbs", "will/scout")));
    assert!(!covers(&e("bbs", "will"), &e("bbs", "willa")));
    assert!(!covers(&e("bbs", "will/scout"), &e("bbs", "will")));
    assert!(!covers(&e("hub", "will"), &e("bbs", "will")));
}

#[test]
fn the_token_hash_binds_terms_exactly() {
    let mut a = query();
    a.terms = vec!["a".into(), "b".into()];
    let mut b = query();
    b.terms = vec!["a\0b".into()];
    assert_ne!(search_hash(&a), search_hash(&b));
    let mut c = query();
    c.terms = vec!["a".into(), "b".into()];
    c.participants = vec![];
    assert_eq!(search_hash(&a), search_hash(&c));
}
