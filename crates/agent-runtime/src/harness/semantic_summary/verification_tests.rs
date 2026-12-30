use super::*;
use crate::runtime::history::HistoryGenerations;

#[test]
fn verification_is_reused_only_on_one_unchanged_lineage() {
    let mut generations = HistoryGenerations::default();
    let mut canonical = history(4);
    let hash = fingerprint(&canonical[..4]).unwrap();
    let checks = std::cell::Cell::new(0);
    let check = |generations: &mut HistoryGenerations,
                 messages: &Arc<[Message]>,
                 prefix: usize,
                 expected: &Fingerprint| {
        generations.verify_summary(messages, prefix, expected, || {
            checks.set(checks.get() + 1);
            verify_prefix(messages, prefix, expected)
        })
    };
    let first = generations.capture(&canonical);
    check(&mut generations, &first.history, 4, &hash).unwrap();
    canonical.push(Message::user("append"));
    let next = generations.capture(&canonical);
    check(&mut generations, &next.history, 4, &hash).unwrap();
    assert_eq!(checks.get(), 1);
    assert!(check(&mut generations, &next.history, 3, &hash).is_err());
    assert!(check(&mut generations, &next.history, 4, &Fingerprint::of("bad")).is_err());
    assert_eq!(checks.get(), 3);
    // A fresh context (resume/fork/rebuild), even with the identical source.
    let mut cold = HistoryGenerations::default();
    let copy = cold.capture(&canonical);
    check(&mut cold, &copy.history, 4, &hash).unwrap();
    assert_eq!(checks.get(), 4);
    canonical[0] = Message::user("changed");
    let changed = generations.capture(&canonical);
    assert!(check(&mut generations, &changed.history, 4, &hash).is_err());
    check(&mut generations, &first.history, 4, &hash).unwrap();
    assert!(check(&mut generations, &changed.history, 4, &hash).is_err());
    assert_eq!(checks.get(), 7);
}

#[test]
#[ignore = "release-mode measurement of 200 pictures and 300k tokens"]
fn measure_full_prefix_verification() {
    let text = "word".repeat(300_000);
    let mut history = vec![Message::user(text)];
    let image = ContentPart::Image {
        url: "x".repeat(250_000),
        detail: None,
    };
    history.push(Message {
        role: Role::User,
        content: vec![image; 200],
    });
    let expected = fingerprint(&history).unwrap();
    let cache = std::sync::Mutex::new(HistoryGenerations::default());
    let generation = cache.lock().unwrap().capture(&history);
    let cached = || {
        let source = std::hint::black_box(&generation.history);
        verify_users(source, source.len(), &[]).unwrap();
        cache
            .lock()
            .unwrap()
            .verify_summary(source, source.len(), &expected, || {
                verify_prefix(source, source.len(), &expected)
            })
            .unwrap();
    };
    cached();
    let mut samples = Vec::new();
    let mut warm = Vec::new();
    let mut append = Vec::new();
    for _ in 0..7 {
        let start = std::time::Instant::now();
        verify(
            std::hint::black_box(&history),
            history.len(),
            &[],
            &expected,
        )
        .unwrap();
        samples.push(start.elapsed());
        // Isolate the append-lineage comparison paid once on capture. Use
        // distinct backing stores as the canonical and shared histories do.
        let start = std::time::Instant::now();
        assert!(crate::runtime::history::messages_match(
            std::hint::black_box(&generation.history),
            std::hint::black_box(&history)
        ));
        cached();
        append.push(start.elapsed());
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            cached();
        }
        warm.push(start.elapsed() / 1000);
    }
    samples.sort();
    append.sort();
    eprintln!(
        "append comparison + warm verification: median {:?}, samples {append:?}",
        append[3]
    );
    warm.sort();
    eprintln!("warm prefix: median {:?}, samples {warm:?}", warm[3]);
    eprintln!("verify: median {:?}, samples {samples:?}", samples[3]);
}
