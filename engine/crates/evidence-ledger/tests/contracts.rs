use evidence_ledger::{Coverage, Error, Ledger};
const PIN: &str = "code:scope:revision";
fn ledger() -> Ledger {
    Ledger::new(PIN, &[1, 2], true, 10, 1, 2).unwrap()
}

#[test]
fn interruption_blocks_delivery_and_a_second_admission() {
    let mut l = ledger();
    l.admit(5).unwrap();
    assert_eq!(l.remaining(), 2);
    assert!(!l.fits(1));
    assert_eq!(l.admit(1), Err(Error::Exchange));
    assert_eq!(l.finish(1), Err(Error::Exchange));
    assert_eq!(ledger().settle(PIN, 0, &[]), Err(Error::Exchange));
}

#[test]
fn settlement_is_atomic_and_invalid_state_is_terminal() {
    for (pin, n, ids, error) in [
        ("trace:scope:revision", 3, [1, 2], Error::Pin),
        ("code:scope:later", 3, [1, 2], Error::Pin),
        ("code:other:revision", 3, [1, 2], Error::Pin),
        (PIN, 3, [1, 3], Error::Membership),
        (PIN, 3, [1, 1], Error::Membership),
        (PIN, 6, [1, 2], Error::Budget),
    ] {
        let mut l = ledger();
        l.admit(5).unwrap();
        assert_eq!(l.settle(pin, n, &ids), Err(error));
        assert_eq!(l.seen(), 0);
        assert_eq!(l.settle(PIN, 2, &[1]), Err(Error::Exchange));
        assert_eq!(l.finish(2), Err(Error::Exchange));
    }
}

#[test]
fn rejected_reply_spends_the_quote_and_preserves_only_previous_support() {
    let mut l = ledger();
    assert_eq!(l.admit(8), Err(Error::Budget));
    l.admit(3).unwrap();
    l.settle(PIN, 2, &[1]).unwrap();
    l.admit(4).unwrap();
    l.settle(PIN, 1, &[]).unwrap();
    assert!(l.supports(PIN, &[1]));
    assert!(!l.supports("other", &[1]));
    assert!(!l.supports(PIN, &[1, 1]));
    assert!(!l.supports(PIN, &[]));
    assert!(!l.supports(PIN, &[1, 2]));
    assert!(l.pending(2));
    assert!(!l.fits(1));
    assert_eq!(l.finish(2), Ok((6, 10)));
}

#[test]
fn envelopes_and_overflow() {
    assert!(Ledger::new("", &[], false, 0, 0, 0).is_err());
    assert!(Ledger::new(PIN, &[1, 1], true, 0, 0, 0).is_err());
    assert!(Ledger::new(PIN, &[], true, usize::MAX, usize::MAX, 1).is_err());
    assert_eq!(ledger().finish(3), Err(Error::Budget));
    let mut l = Ledger::new(PIN, &[], true, usize::MAX, 1, 2).unwrap();
    assert_eq!(l.coverage(), Coverage::Complete);
    assert!(!l.supports(PIN, &[]));
    l.admit(usize::MAX - 3).unwrap();
    l.settle(PIN, 1, &[]).unwrap();
    assert_eq!(l.finish(2), Ok((4, usize::MAX)));
}

#[test]
fn repeated_observations_compose_without_refunding_unused_bytes() {
    for closed in [false, true] {
        for a in 0..16u32 {
            for b in 0..16u32 {
                for width in 0..=24 {
                    let mut l = Ledger::new(PIN, &[3, 2, 1, 0], closed, 55, 3, 4).unwrap();
                    let mut seen = 0u32;
                    for bits in [a, b] {
                        let ids: Vec<_> = (0..4).filter(|i| bits & (1 << i) != 0).collect();
                        l.admit(24).unwrap();
                        l.settle(PIN, width, &ids).unwrap();
                        seen |= bits;
                        assert_eq!(l.seen(), seen.count_ones() as usize);
                        assert_eq!(
                            l.coverage(),
                            if !closed {
                                Coverage::Unknown
                            } else if seen == 15 {
                                Coverage::Complete
                            } else {
                                Coverage::Incomplete
                            }
                        );
                        assert_eq!(l.supports(PIN, &[1, 2]), seen & 6 == 6);
                    }
                    assert!(!l.fits(1));
                    assert_eq!(l.finish(4), Ok((7 + 2 * width, 55)));
                }
            }
        }
    }
}
