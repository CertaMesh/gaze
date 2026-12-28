use gaze::{PiiClass, Scope, Session};

#[test]
fn concurrent_issuance_preserves_live_and_exported_mappings() {
    let session = Session::new(Scope::Conversation("shared".into())).unwrap();
    let other = Session::new(Scope::Ephemeral).unwrap();
    let mut stale = session.begin_transaction();
    stale.tokenize(&PiiClass::Name, "discarded").unwrap();
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let session = &session;
            let start = &start;
            let other = &other;
            scope.spawn(move || {
                start.wait();
                for i in 0..16 {
                    let raw = format!("試験🦀-{worker}-{i}");
                    let token = session.tokenize(&PiiClass::Name, &raw).unwrap();
                    assert_eq!(session.restore_strict_text(&token).unwrap(), raw);
                    assert!(other.restore_strict_text(&token).is_err());
                    assert_eq!(session.restore(&format!("{token}x")), None);
                    if i % 5 == 0 {
                        let restored = Session::import(session.export().unwrap()).unwrap();
                        assert_eq!(restored.restore_strict_text(&token).unwrap(), raw);
                    }
                }
            });
        }
    });
    assert!(stale.commit().is_err());
    assert_eq!(session.tokens().len(), 64);
    let literal = session.tokens()[0].clone();
    let wrapped = session.tokenize(&PiiClass::Name, &literal).unwrap();
    assert_eq!(session.restore_strict_text(&wrapped).unwrap(), literal);
}
