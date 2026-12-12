//! The FlatBuffers messages compiled from `schema/abt.fbs` (P-1.1): owned
//! types round trip through a control payload, derive serde, and have a
//! canonical form whose hash does not depend on the wire bytes (P-6).

use abt_wire::canonical::Canonical;
use abt_wire::convert::{decode, encode};
use abt_wire::generated::abt::wire::{ColumnType, KernelOp, KernelRequest, MapRequest, Numerics, ParamValue};
use abt_wire::{ErrorCode, ErrorMessage, Hello, Layer, Message, PROTOCOL};

fn hello() -> Hello {
    Hello {
        protocol: PROTOCOL.to_string(),
        layer: Layer::Kernel,
        client: Some("abt test".into()),
        capabilities: Some(vec!["query".into(), "contract".into()]),
    }
}

#[test]
fn messages_round_trip_through_a_control_payload() {
    for m in [
        Message::Hello(Box::new(hello())),
        Message::Error(Box::new(ErrorMessage {
            code: ErrorCode::Unresolved,
            message: Some("need 1: close@1d".into()),
            need: None,
            over_budget: None,
        })),
    ] {
        let payload = encode(m.clone());
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize, payload.len() - 4);
        assert_eq!(decode(&payload).unwrap(), m);
    }
}

#[test]
fn a_damaged_payload_is_refused() {
    let payload = encode(Message::Hello(Box::new(hello())));
    assert!(decode(&payload[..payload.len() - 1]).is_err());
    assert!(decode(&[1, 0]).is_err());
    let mut wrong = payload.clone();
    wrong[0] ^= 1;
    assert!(decode(&wrong).is_err());
}

#[test]
fn owned_types_have_a_canonical_form() {
    let h = hello();
    let text = h.canonical().unwrap();
    assert_eq!(text, r#"{"capabilities":["query","contract"],"client":"abt test","layer":"Kernel","protocol":"1.5"}"#);
    let json = serde_json::to_string(&h).unwrap();
    let back: Hello = serde_json::from_str(&json).unwrap();
    assert_eq!(back, h);
    assert_eq!(back.canonical_hash().unwrap(), h.canonical_hash().unwrap());
}

/// The additions of `07-storage.md` (protocol 1.1, P-7 a minor version):
/// the `Tick` column type, the `Exact` numerics and the `map` request
/// round trip, and a request's `ticks` flag is in its canonical form.
#[test]
fn the_storage_additions_round_trip() {
    let m = Message::MapRequest(Box::new(MapRequest {
        view: None,
        relation: "equity.close".into(),
        columns: Some(vec!["close".into(), "volume".into()]),
        level: Some("1d".into()),
        from_entity: 1,
        to_entity: Some(1_000),
    }));
    assert_eq!(decode(&encode(m.clone())).unwrap(), m);
    assert_eq!(serde_json::to_string(&ColumnType::Tick).unwrap(), "\"Tick\"");
    assert_eq!(serde_json::to_string(&Numerics::Exact).unwrap(), "\"Exact\"");
    assert!(PROTOCOL.starts_with("1."), "a minor version: {}", PROTOCOL);
}

/// A run request as protocol 1.3 wrote it: every field 1.4 adds left out.
fn run_request_1_3() -> KernelRequest {
    KernelRequest {
        op: KernelOp::Run,
        sources: None,
        strategy: Some("momentum".into()),
        point: Some(vec![ParamValue {
            name: "lookback".into(),
            value: "60".into(),
        }]),
        what: None,
        run_id: None,
        text: None,
        to_seq: Some(7),
        start: Some(-3),
        end: None,
        memory_budget: None,
        pushdown: true,
        progress_every: None,
        checkpoint_every: None,
        from_checkpoint: None,
        horizon: None,
        received_by: None,
        plan_step: Some("{}".into()),
        embargo_mask: None,
        observe: Some(vec!["scale".into()]),
        mode: None,
        session: None,
        deployment: None,
        history: None,
        threads: None,
        evaluator: None,
    }
}

/// Protocol 1.4 (P-7, ERRATA E-180) adds a run request's `history`,
/// `threads` and `evaluator`. A request that sets none of them has the
/// canonical bytes 1.3 rendered (pinned here: the 1.3 members, each absent
/// one a `null`, and no member of 1.4's), and decodes with the three
/// absent, which a kernel reads as the whole history; set, they are in the
/// canonical form and round trip through a control payload.
#[test]
fn a_1_3_run_request_keeps_its_canonical_bytes_and_1_4_adds_its_history_threads_and_evaluator() {
    assert_eq!(PROTOCOL, "1.5");
    const REQUEST: &str = r#"{"checkpoint_every":null,"deployment":null,"embargo_mask":null,"end":null,"from_checkpoint":null,"horizon":null,"memory_budget":null,"mode":null,"observe":["scale"],"op":"Run","plan_step":"{}","point":[{"name":"lookback","value":"60"}],"progress_every":null,"pushdown":true,"received_by":null,"run_id":null,"session":null,"sources":null,"start":-3,"strategy":"momentum","text":null,"to_seq":7,"what":null}"#;
    let old = run_request_1_3();
    assert_eq!(old.canonical().unwrap(), REQUEST);
    let m = Message::KernelRequest(Box::new(old.clone()));
    let Message::KernelRequest(back) = decode(&encode(m)).unwrap() else { panic!("another message") };
    assert_eq!(*back, old);
    assert!(back.history.is_none() && back.threads.is_none() && back.evaluator.is_none());

    let mut new = old.clone();
    new.history = Some("window".into());
    new.threads = Some(4);
    new.evaluator = Some("block".into());
    let text = new.canonical().unwrap();
    assert!(
        text.contains(r#""history":"window""#) && text.contains(r#""threads":4"#) && text.contains(r#""evaluator":"block""#),
        "{}",
        text
    );
    assert_ne!(new.canonical_hash().unwrap(), old.canonical_hash().unwrap());
    let m = Message::KernelRequest(Box::new(new.clone()));
    assert_eq!(decode(&encode(m.clone())).unwrap(), m);
    // One of them set leaves the other two out.
    let mut one = old.clone();
    one.history = Some("all".into());
    let text = one.canonical().unwrap();
    assert!(text.contains(r#""history":"all""#) && !text.contains("threads") && !text.contains("evaluator"), "{}", text);
}

/// The words of the halt of a run that keeps only its window are protocol
/// (ERRATA E-180, E-181): a kernel service writes them into the last
/// frame's `status`, a free string, and the query layer reads them there to
/// make the run again with its whole history. Pinned, so that rewording the
/// halt is a visible change of 1.4; a tuple's halt carries the words every
/// such halt does.
#[test]
fn the_words_of_a_window_runs_halt_are_pinned() {
    assert_eq!(abt_wire::BEHIND_WINDOW, "behind the window the run keeps");
    assert_eq!(abt_wire::LATE_BEHIND_WINDOW, "received behind the window the run keeps");
    assert!(abt_wire::LATE_BEHIND_WINDOW.contains(abt_wire::BEHIND_WINDOW));
}
