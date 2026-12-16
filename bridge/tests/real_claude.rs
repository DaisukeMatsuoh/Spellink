//! Runs the real `claude` (the owner's own login) to see that the warm start works end to end and
//! how much time it saves. Not part of the usual run: `cargo test --test real_claude -- --ignored --nocapture`.
//! It asks a few tiny questions (a few cents of the subscription's allowance at most).

use spellink_bridge::provider::claudecode::Runner;
use spellink_bridge::provider::{Provider, Request, Sink, system_prompt};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How long until the first text, and the whole answer.
async fn ask(r: &Runner, system: &str, question: &str) -> (Duration, Duration, String) {
    let started = Instant::now();
    let first: Arc<Mutex<Option<Duration>>> = Arc::new(Mutex::new(None));
    let f = first.clone();
    let sink = Sink {
        text: Arc::new(move |_| {
            f.lock().unwrap().get_or_insert(started.elapsed());
        }),
        activity: Arc::new(|_| {}),
        tool: Arc::new(|_| {}),
    };
    let request = Request { system: system.into(), question: question.into(), lang: "en".into(), ..Default::default() };
    let answer = r.ask(request, sink, CancellationToken::new()).await.expect("the real CLI answers");
    let first = first.lock().unwrap().unwrap_or_default();
    (first, started.elapsed(), answer)
}

#[tokio::test]
#[ignore = "runs the real claude"]
async fn the_warm_start_works_with_the_real_cli_and_is_faster() {
    let r = Runner::new("claude", "").unwrap();
    let system = system_prompt("en", 60);
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|s| eprintln!("  [log] {s}"));
    let (mut cold, mut warm) = (Vec::new(), Vec::new());
    for i in 0..3 {
        let (first, whole, answer) = ask(&r, &system, "What is 2+2? Answer with the number only.").await;
        eprintln!("cold {i}: first text {first:?}, whole {whole:?}, answer {answer:?}");
        assert!(answer.contains('4'));
        cold.push(first);

        r.prepare(system.clone(), "en".into(), log.clone()).await;
        tokio::time::sleep(Duration::from_millis(2500)).await; // the handwriting being read
        let (first, whole, answer) = ask(&r, &system, "What is 2+2? Answer with the number only.").await;
        eprintln!("warm {i}: first text {first:?} after the question, whole {whole:?}, answer {answer:?}");
        assert!(answer.contains('4'), "the warm process answered: {answer:?}");
        warm.push(first);
    }
    cold.sort();
    warm.sort();
    eprintln!("median first text: cold {:?}, warm {:?}", cold[1], warm[1]);
    assert!(warm[1] < cold[1], "the warm start is faster at the median");
}
