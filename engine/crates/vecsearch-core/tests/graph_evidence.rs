use vecsearch_core::graph::{evidence::*, runtime::Meter};

fn stamp() -> Stamp {
    Stamp {
        scope: "A".into(),
        schema: 1,
        generation: 1,
        restore: Some("publish-1".into()),
        query: "neighbors(1) after (3,9)".into(),
        order: "rank,id".into(),
    }
}

#[test]
fn continuation_checks_reauthorization_key_scope_and_expiry() {
    let meter = Meter::new(Default::default(), 100, 4096).unwrap();
    let mut ticket = Reference::new(stamp(), Kind::Cursor, 10, vec![3, 9]);
    let mut check =
        |now, allowed, kind, current| ticket.check(&current, kind, now, allowed, &meter);
    assert_eq!(
        check(2, false, Kind::Cursor, stamp()),
        Err(RefError::Denied)
    );
    assert_eq!(
        check(
            2,
            true,
            Kind::Cursor,
            Stamp {
                scope: "B".into(),
                ..stamp()
            }
        ),
        Err(RefError::Denied)
    );
    assert_eq!(
        check(10, true, Kind::Cursor, stamp()),
        Err(RefError::Expired)
    );
    assert_eq!(
        check(2, true, Kind::Source, stamp()),
        Err(RefError::Invalid)
    );
    for stamp in [
        Stamp {
            query: "neighbors(1) after (3,7)".into(),
            ..stamp()
        },
        Stamp {
            order: "id".into(),
            ..stamp()
        },
    ] {
        assert_eq!(check(2, true, Kind::Cursor, stamp), Err(RefError::Invalid));
    }
    assert_eq!(
        check(2, true, Kind::Cursor, stamp()),
        Ok(Use::Current(vec![3, 9]))
    );
    assert_eq!(check(2, true, Kind::Cursor, stamp()), Err(RefError::Replay));
}

#[test]
fn repeated_sequence_requires_independent_restore_and_one_shared_restart() {
    let meter = Meter::new(Default::default(), 3, 4096).unwrap();
    let mut r = Reference::new(stamp(), Kind::Source, 10, ());
    assert_eq!(
        r.check(
            &Stamp {
                restore: None,
                ..stamp()
            },
            Kind::Source,
            2,
            true,
            &meter
        ),
        Err(RefError::Unavailable)
    );
    let restored = Stamp {
        restore: Some("publish-2".into()),
        ..stamp()
    };
    let prior = std::rc::Rc::new(vec![3, 9]);
    let mut source = Reference::new(stamp(), Kind::Source, 10, prior.clone());
    assert_eq!(
        source.check(&restored, Kind::Source, 2, true, &meter),
        Ok(Use::Restart)
    );
    assert_eq!(std::rc::Rc::strong_count(&prior), 1);
    let mut page = Reference::new(restored, Kind::Cursor, 10, ());
    assert_eq!(
        page.check(&stamp(), Kind::Cursor, 2, true, &meter.clone()),
        Err(RefError::Unavailable)
    );
    assert_eq!(
        page.check(&stamp(), Kind::Cursor, 2, true, &meter),
        Err(RefError::Limit)
    );
}
