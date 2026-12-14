//! Production landing stack: Titan multi-builder bundles, empirical auction model, real-money
//! safety guard and the on-chain PnL ledger.
//!
//! Flow per candidate: `auction::optimal_bid_bps` -> simulate (evm2 fork + `eth_callBundle`) ->
//! [safety::SafetyGuard::authorize_send] -> [titan::sign_eip1559] -> [titan::LandingClient::send_bundle]
//! -> [ledger::Ledger::append] (BundleSubmitted) -> on-chain receipt reconciliation
//! (ReceiptConfirmed / BundleMissed) -> [auction::AuctionModel::observe].

pub mod auction;
pub mod autopsy;
pub mod competitor;
pub mod ledger;
pub mod live_loop;
pub mod mempool;
pub mod mev_share;
pub mod safety;
pub mod titan;
pub mod ws;

pub use auction::{AuctionModel, BidOutcome, BidPaymentSplit, optimize_bid_payment_split};
pub use autopsy::{
    AutopsyReport, AutopsyStats, CompetitorAutopsyEngine, LandedBlockSnapshot, LandedTxTrace,
    MissRootCause, MissedBundleSpec, WinningRivalProfile,
};
pub use competitor::{
    AdversarialBidder, BidContext, BuilderBid, BuilderBidSchedule, CompetitorObservation,
    CompetitorTracker, OpportunityKind, RivalPrediction, RivalTraceObservation,
};
pub use ledger::{
    Ledger, LedgerRecord, LedgerStats, MissReason, OnChainReceipt, ReconcileOutcome,
    SearcherTxManifest, reconcile_searcher_receipt,
};
pub use live_loop::{
    LiveSlotDriver, LiveSlotIo, PendingBundle, PendingBundleTracker, ReceiptInfo,
    identify_block_builder,
};
pub use mempool::PoolSnapshot;
pub use safety::{BundleIntent, GuardDenial, SafetyConfig, SafetyGuard, SendMode, SendPermit, SimVerification};
pub use titan::{
    BuilderKind, BuilderSet, ComboBundleBuilder, ComboBundlePlan, EscalationConfig,
    EscalationDecision, FlashbotsAuth, LandingClient, MidSlotEscalator, MultiVictimBundleBuilder,
    MultiVictimBundlePlan, MultiVictimPair, SearcherSigner,
};

#[cfg(test)]
mod tests {
    use super::auction::*;
    use super::ledger::*;
    use super::safety::*;
    use super::titan::*;
    use alloy_primitives::{Address, B256, Bytes, Signature, U256, hex};
    use alloy_signer_local::PrivateKeySigner;
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener},
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    // ---------------------------------------------------------------- helpers

    const T0: u64 = 20_000 * 86_400 + 3_600; // 01:00 UTC on day 20000
    const DAY: u64 = 86_400;
    const ETH: u128 = 1_000_000_000_000_000_000;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let p = std::env::temp_dir().join(format!("mevlanding-{tag}-{}-{}-{nanos}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_signer(byte: u8) -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap()
    }

    fn guard(dir: &TempDir, mode: SendMode) -> SafetyGuard {
        SafetyGuard::new(SafetyConfig::new(dir.path(), mode))
    }

    fn intent(head: u64) -> BundleIntent {
        BundleIntent {
            current_head: head,
            target_block: head + 1,
            base_fee_wei: 2_000_000_000,
            max_fee_per_gas_wei: 4_000_000_000,
            gas_limit: 400_000,
        }
    }

    fn good_sim(target: u64) -> SimVerification {
        SimVerification {
            target_block: target,
            sim_ok: true,
            net_profit_wei: 10_000_000_000_000_000,
            gas_used: 300_000,
            bid_wei: 5_000_000_000_000_000,
            executor_has_profit_guard: true,
        }
    }

    fn tx_params(nonce: u64) -> TxParams {
        TxParams {
            chain_id: 1,
            nonce,
            gas_limit: 300_000,
            max_fee_per_gas: 4_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: Address::repeat_byte(0xee),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    // ------------------------------------------------- mock builder (std only)

    #[derive(Clone, Copy)]
    enum Behavior {
        Accept,
        Hang(u64),
        Http500,
        RpcError,
    }

    struct Mock {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
    }

    impl Mock {
        fn url(&self) -> String {
            format!("http://127.0.0.1:{}", self.addr.port())
        }
    }

    fn spawn_mock(b: Behavior) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::new(Mutex::new(Vec::new()));
        let (h2, s2) = (hits.clone(), seen.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut c) = conn else { continue };
                let (h3, s3) = (h2.clone(), s2.clone());
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = c.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut len = 0usize;
                    let mut sig = String::new();
                    for l in head.lines() {
                        let low = l.to_ascii_lowercase();
                        if let Some(v) = low.strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                        if low.starts_with("x-flashbots-signature:") {
                            sig = l.split_once(':').unwrap().1.trim().to_string();
                        }
                    }
                    while buf.len() < header_end + len {
                        let n = c.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    h3.fetch_add(1, Ordering::SeqCst);
                    s3.lock().unwrap().push((sig, buf[header_end..].to_vec()));
                    let (status, body) = match b {
                        Behavior::Accept => ("200 OK", r#"{"jsonrpc":"2.0","id":1,"result":{"bundleHash":"0xabc123"}}"#),
                        Behavior::RpcError => ("200 OK", r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"bad bundle"}}"#),
                        Behavior::Http500 => ("500 Internal Server Error", "{}"),
                        Behavior::Hang(ms) => {
                            std::thread::sleep(Duration::from_millis(ms));
                            return;
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = c.write_all(resp.as_bytes());
                });
            }
        });
        Mock { addr, hits, seen }
    }

    fn signed_bundle(guard: &SafetyGuard, target: u64) -> BundleRequest {
        let s = SearcherSigner::from_signer(test_signer(7));
        let tx = sign_eip1559(guard, &s, &tx_params(0)).unwrap();
        let mut b = BundleRequest::new(target);
        b.push(&tx).unwrap();
        b
    }

    fn client_for(mocks: &[(&BuilderKind, &Mock)], ms: u64) -> LandingClient {
        let mut set = BuilderSet::empty();
        for (k, m) in mocks {
            set.push(**k, &m.url()).unwrap();
        }
        LandingClient::new(set, FlashbotsAuth::new(test_signer(9))).unwrap().with_timeout_ms(ms)
    }

    fn recover_header(header: &str, body: &[u8]) -> Address {
        let (addr, sig) = header.split_once(':').unwrap();
        let sig = sig.strip_prefix("0x").unwrap();
        let bytes = hex::decode(sig).unwrap();
        assert_eq!(bytes.len(), 65);
        let s = Signature::from_raw(&bytes).unwrap();
        let rec = s.recover_address_from_msg(FlashbotsAuth::message_for_body(body).as_bytes()).unwrap();
        assert_eq!(addr.parse::<Address>().unwrap(), rec, "claimed address must equal recovered signer");
        rec
    }

    // ------------------------------------------------------------ titan tests

    #[test]
    fn flashbots_signature_header_format_and_recovery() {
        let auth = FlashbotsAuth::new(test_signer(9));
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"eth_sendBundle","params":[{"txs":[],"blockNumber":"0x1"}]}"#;
        let h = auth.header_value(body).unwrap();
        let (addr, sig) = h.split_once(':').unwrap();
        assert!(addr.starts_with("0x") && addr.len() == 42, "address part: {addr}");
        assert!(sig.starts_with("0x") && sig.len() == 2 + 130, "sig part len {}", sig.len());
        assert!(sig[2..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(addr, auth.address().to_string());
        assert_eq!(recover_header(&h, body), auth.address());
        // v byte is 27/28 (Ethereum personal-sign convention)
        let v = u8::from_str_radix(&sig[sig.len() - 2..], 16).unwrap();
        assert!(v == 27 || v == 28, "v = {v}");
    }

    #[test]
    fn signature_covers_hex_string_of_keccak_not_raw_hash_bytes() {
        let auth = FlashbotsAuth::new(test_signer(9));
        let body = b"{\"hello\":\"world\"}";
        let msg = FlashbotsAuth::message_for_body(body);
        assert_eq!(msg.len(), 66);
        assert!(msg.starts_with("0x"));
        let h = auth.header_value(body).unwrap();
        let sig = Signature::from_raw(&hex::decode(h.split_once(":0x").unwrap().1).unwrap()).unwrap();
        let raw_hash = alloy_primitives::keccak256(body);
        let wrong = sig.recover_address_from_msg(raw_hash.as_slice()).unwrap();
        assert_ne!(wrong, auth.address(), "signing raw hash bytes would be wrong for Flashbots");
        // a different body gives a different signature
        assert_ne!(h, auth.header_value(b"{\"hello\":\"mars\"}").unwrap());
        // deterministic for the same body (RFC6979)
        assert_eq!(h, auth.header_value(body).unwrap());
    }

    #[test]
    fn bodies_are_bundle_only_methods() {
        let dir = TempDir::new("body");
        let g = guard(&dir, SendMode::DryRun);
        let b = signed_bundle(&g, 0x1234);
        let send: serde_json::Value = serde_json::from_slice(&LandingClient::send_body(&b).unwrap()).unwrap();
        assert_eq!(send["method"], "eth_sendBundle");
        assert_eq!(send["params"][0]["blockNumber"], "0x1234");
        assert_eq!(send["params"][0]["txs"].as_array().unwrap().len(), 1);
        assert!(send["params"][0]["txs"][0].as_str().unwrap().starts_with("0x02"));
        let call: serde_json::Value = serde_json::from_slice(&LandingClient::call_body(&b).unwrap()).unwrap();
        assert_eq!(call["method"], "eth_callBundle");
        assert_eq!(call["params"][0]["stateBlockNumber"], "latest");
        // empty bundles are refused
        assert!(matches!(LandingClient::send_body(&BundleRequest::new(1)), Err(LandingError::BadBundleSize)));
    }

    #[test]
    fn no_raw_transaction_submission_exists_in_landing_sources() {
        let forbidden = concat!("eth_send", "RawTransaction");
        let alt = concat!("send_raw", "_transaction");
        for (name, src) in [
            ("titan.rs", include_str!("titan.rs")),
            ("auction.rs", include_str!("auction.rs")),
            ("competitor.rs", include_str!("competitor.rs")),
            ("safety.rs", include_str!("safety.rs")),
            ("ledger.rs", include_str!("ledger.rs")),
            ("autopsy.rs", include_str!("autopsy.rs")),
            ("mev_share.rs", include_str!("mev_share.rs")),
        ] {
            assert!(!src.contains(forbidden), "{name} must not contain {forbidden}");
            assert!(!src.contains(alt), "{name} must not contain {alt}");
        }
        assert!(include_str!("titan.rs").contains(METHOD_SEND_BUNDLE));
    }

    #[test]
    fn builder_set_is_bounded_and_titan_is_primary() {
        let s = BuilderSet::titan_only();
        assert_eq!(s.len(), 1);
        assert_eq!(s.iter().next().unwrap().kind, BuilderKind::Titan);
        assert_eq!(s.iter().next().unwrap().url, TITAN_URL);
        let all = BuilderSet::fanout_all();
        assert_eq!(all.len(), 11);
        assert!(all.len() <= crate::limits::MAX_BUILDERS);
        assert_eq!(BuilderSet::from_cli("all").unwrap().len(), 11);
        assert_eq!(BuilderSet::from_cli("titan").unwrap().len(), 1);
        assert_eq!(BuilderSet::from_cli("quasar,titan,eureka,https://custom.example").unwrap().len(), 4);
        assert!(BuilderSet::from_cli("").is_err());
        let mut full = BuilderSet::empty();
        for i in 0..crate::limits::MAX_BUILDERS {
            full.push(BuilderKind::Custom, &format!("https://b{i}.example")).unwrap();
        }
        assert!(matches!(full.push(BuilderKind::Custom, "https://x.example"), Err(LandingError::TooManyBuilders)));
        assert!(matches!(BuilderSet::empty().push(BuilderKind::Custom, "http://evil.example"), Err(LandingError::InsecureBuilderUrl)));
        assert_eq!(MAX_BUILDERS_CHECK, crate::limits::MAX_BUILDERS);
        assert_eq!(REQUEST_TIMEOUT_MS, 2_500);
    }
    const MAX_BUILDERS_CHECK: usize = 16;

    #[test]
    fn eip1559_signing_roundtrip_and_validation() {
        use alloy_consensus::TxEnvelope;
        use alloy_eips::eip2718::Decodable2718;
        let dir = TempDir::new("sign");
        let g = guard(&dir, SendMode::DryRun);
        let s = SearcherSigner::from_signer(test_signer(7));
        let tx = sign_eip1559(&g, &s, &tx_params(5)).unwrap();
        assert_eq!(tx.raw[0], 0x02);
        let env = TxEnvelope::decode_2718(&mut tx.raw.as_ref()).unwrap();
        let TxEnvelope::Eip1559(signed) = &env else { panic!("expected an EIP-1559 envelope") };
        let who = signed.signature().recover_address_from_prehash(&signed.signature_hash()).unwrap();
        assert_eq!(who, s.address());
        assert_eq!(*signed.hash(), tx.hash);
        assert_eq!(env.tx_hash(), &tx.hash);
        let mut bad = tx_params(0);
        bad.gas_limit = 0;
        assert!(matches!(sign_eip1559(&g, &s, &bad), Err(LandingError::BadTx(_))));
        let mut bad = tx_params(0);
        bad.max_fee_per_gas = 1;
        assert!(matches!(sign_eip1559(&g, &s, &bad), Err(LandingError::BadTx(_))));
        let mut bad = tx_params(0);
        bad.chain_id = 0;
        assert!(matches!(sign_eip1559(&g, &s, &bad), Err(LandingError::BadTx(_))));
    }

    #[test]
    fn searcher_key_is_never_printed() {
        let s = SearcherSigner::from_signer(test_signer(0x42));
        let dbg = format!("{s:?}");
        assert!(dbg.contains("redacted"));
        assert!(!dbg.contains("4242424242424242"), "debug leaked key material");
        let err = LandingError::InvalidKey.to_string();
        assert!(!err.contains("0x"), "error must not echo key material: {err}");
    }

    #[test]
    fn signing_is_blocked_by_both_kill_switches() {
        let dir = TempDir::new("signkill");
        let g = guard(&dir, SendMode::DryRun);
        let s = SearcherSigner::from_signer(test_signer(7));
        g.trip_kill();
        assert!(matches!(sign_eip1559(&g, &s, &tx_params(0)), Err(LandingError::Denied(GuardDenial::KillSwitchAtomic))));
        g.reset_kill();
        assert!(sign_eip1559(&g, &s, &tx_params(0)).is_ok());
        std::fs::write(dir.path().join(KILL_FILE_NAME), b"stop").unwrap();
        assert!(matches!(sign_eip1559(&g, &s, &tx_params(0)), Err(LandingError::Denied(GuardDenial::KillSwitchFile))));
    }

    #[test]
    fn parallel_submission_accepts_rejects_and_times_out_within_bound() {
        let ok = spawn_mock(Behavior::Accept);
        let rpc_err = spawn_mock(Behavior::RpcError);
        let h500 = spawn_mock(Behavior::Http500);
        let hang = spawn_mock(Behavior::Hang(5_000));
        let dir = TempDir::new("send");
        let mut g = guard(&dir, SendMode::Live);
        let bundle = signed_bundle(&g, 101);
        let permit = g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap();
        let c = client_for(
            &[(&BuilderKind::Titan, &ok), (&BuilderKind::Quasar, &rpc_err), (&BuilderKind::BuilderNet, &h500), (&BuilderKind::Beaverbuild, &hang)],
            400,
        );
        let t = Instant::now();
        let rep = rt().block_on(c.send_bundle(&g, &permit, &bundle)).unwrap();
        let el = t.elapsed();
        assert!(el < Duration::from_millis(1_500), "parallel + bounded, took {el:?}");
        assert!(!rep.dry_run);
        assert_eq!(rep.count, 4);
        let r = rep.results();
        assert_eq!(r[0].status, BuilderStatus::Accepted);
        assert_eq!(r[0].bundle_hash.as_deref(), Some("0xabc123"));
        assert_eq!(r[1].status, BuilderStatus::Rejected);
        assert_eq!(r[1].detail.as_deref(), Some("bad bundle"));
        assert_eq!(r[2].status, BuilderStatus::Rejected);
        assert_eq!(r[3].status, BuilderStatus::Timeout);
        assert_eq!(rep.accepted(), 1);
        assert_eq!(rep.first_bundle_hash(), Some("0xabc123"));
        // the builder saw an identical body + a valid signature from the identity key
        let seen = ok.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, LandingClient::send_body(&bundle).unwrap());
        assert_eq!(recover_header(&seen[0].0, &seen[0].1), c.identity());
        g.finish_bundle(permit);
        assert_eq!(g.pending(), 0);
    }

    #[test]
    fn dry_run_permit_never_touches_the_network() {
        let m = spawn_mock(Behavior::Accept);
        let dir = TempDir::new("dry");
        let mut g = guard(&dir, SendMode::DryRun);
        let bundle = signed_bundle(&g, 51);
        let permit = g.authorize_send(T0, &intent(50), &good_sim(51)).unwrap();
        assert!(!permit.is_live());
        assert_eq!(permit.require_live(), Err(GuardDenial::DryRunMode));
        let c = client_for(&[(&BuilderKind::Titan, &m)], 400);
        let rep = rt().block_on(c.send_bundle(&g, &permit, &bundle)).unwrap();
        assert!(rep.dry_run && rep.count == 0);
        assert_eq!(m.hits.load(Ordering::SeqCst), 0, "dry run must not send");
    }

    #[test]
    fn send_refuses_mismatched_permit_and_kill_switch_after_authorization() {
        let m = spawn_mock(Behavior::Accept);
        let dir = TempDir::new("sendkill");
        let mut g = guard(&dir, SendMode::Live);
        let bundle = signed_bundle(&g, 201);
        let permit = g.authorize_send(T0, &intent(200), &good_sim(201)).unwrap();
        let c = client_for(&[(&BuilderKind::Titan, &m)], 400);
        // wrong target block for this permit
        let other = signed_bundle(&g, 305);
        assert!(matches!(
            rt().block_on(c.send_bundle(&g, &permit, &other)),
            Err(LandingError::Denied(GuardDenial::PermitMismatch))
        ));
        // kill switch tripped AFTER authorization still stops the send
        g.trip_kill();
        assert!(matches!(
            rt().block_on(c.send_bundle(&g, &permit, &bundle)),
            Err(LandingError::Denied(GuardDenial::KillSwitchAtomic))
        ));
        g.reset_kill();
        std::fs::write(dir.path().join(KILL_FILE_NAME), b"x").unwrap();
        assert!(matches!(
            rt().block_on(c.send_bundle(&g, &permit, &bundle)),
            Err(LandingError::Denied(GuardDenial::KillSwitchFile))
        ));
        assert_eq!(m.hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn call_bundle_parses_simulation_results() {
        let m = spawn_mock(Behavior::Accept);
        let dir = TempDir::new("call");
        let g = guard(&dir, SendMode::DryRun);
        let bundle = signed_bundle(&g, 9);
        let c = client_for(&[(&BuilderKind::Titan, &m)], 400);
        let rep = rt().block_on(c.call_bundle(&bundle)).unwrap();
        assert_eq!(rep.count, 1);
        // the mock answers sendBundle-shaped data: accepted but zero gas -> not a passing sim
        assert_eq!(rep.outcomes[0].status, BuilderStatus::Accepted);
        assert!(!rep.outcomes[0].sim_ok());
        let seen = m.seen.lock().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&seen[0].1).unwrap();
        assert_eq!(v["method"], "eth_callBundle");

        let ok = parse_call_result(
            BuilderKind::Titan,
            12,
            &serde_json::json!({"totalGasUsed": 286000, "coinbaseDiff": "5000000000000000", "bundleHash": "0xbeef",
                                 "results": [{"txHash": "0x1", "gasUsed": 286000}]}),
        );
        assert!(ok.sim_ok());
        assert_eq!(ok.total_gas_used, 286_000);
        assert_eq!(ok.coinbase_diff_wei, 5_000_000_000_000_000);
        let bad = parse_call_result(
            BuilderKind::Titan,
            12,
            &serde_json::json!({"totalGasUsed": 90000, "results": [{"error": "execution reverted"}]}),
        );
        assert!(!bad.sim_ok());
        assert_eq!(bad.first_error.as_deref(), Some("execution reverted"));
    }

    // ----------------------------------------------------------- auction tests

    #[test]
    fn calibration_is_consistent() {
        use calibration::*;
        let sum = SHARE_TITAN_BPS as u32 + SHARE_QUASAR_BPS as u32 + SHARE_BUILDERNET_BPS as u32 + SHARE_BEAVERBUILD_BPS as u32;
        assert!(sum <= 10_000);
        assert!(SHARE_TITAN_BPS > SHARE_QUASAR_BPS && SHARE_TITAN_BPS > SHARE_BUILDERNET_BPS, "Titan is the largest builder");
        assert_eq!(LAST_BLOCK - FIRST_BLOCK + 1, BLOCKS_SAMPLED as u64);
        assert!(BLOCKS_SAMPLED >= 30);
        assert!(PROPOSER_PAYMENT_P10_WEI < PROPOSER_PAYMENT_P50_WEI && PROPOSER_PAYMENT_P50_WEI < PROPOSER_PAYMENT_P90_WEI);
        assert!(TOP_TX_PAYOUT_P10_WEI < TOP_TX_PAYOUT_P50_WEI && TOP_TX_PAYOUT_P50_WEI < TOP_TX_PAYOUT_P90_WEI);
        let m = AuctionModel::default();
        assert!((m.market_share() - SHARE_TITAN_BPS as f64 / 10_000.0).abs() < 1e-9);
        let all = AuctionModel::for_builders(&[BuilderKind::Titan, BuilderKind::Quasar, BuilderKind::BuilderNet, BuilderKind::Flashbots]);
        assert!(all.market_share() > m.market_share(), "fanout widens coverage");
        // duplicates are not double counted
        let dup = AuctionModel::for_builders(&[BuilderKind::Titan, BuilderKind::Titan]);
        assert!((dup.market_share() - m.market_share()).abs() < 1e-9);
    }

    #[test]
    fn landing_probability_is_monotone_and_bounded() {
        let m = AuctionModel::default();
        let gross = ETH / 50; // 0.02 ETH
        let mut prev = -1.0;
        for bps in (500..=9_900).step_by(100) {
            let bid = AuctionModel::bid_wei_for_bps(gross, bps);
            let p = m.landing_probability(bid, gross, 0);
            assert!((0.0..=1.0).contains(&p));
            assert!(p >= prev, "monotone non-decreasing in bid: bps {bps} p {p} prev {prev}");
            prev = p;
        }
        assert!(prev > 0.0);
        assert!(prev <= m.market_share() + 1e-12, "never above market share");
        // decreasing in observed rival
        let bid = AuctionModel::bid_wei_for_bps(gross, 8_000);
        let mut prev = 2.0;
        for rival in [ETH / 1000, ETH / 200, ETH / 100, ETH / 50, ETH / 20] {
            let p = m.landing_probability(bid, gross, rival);
            assert!(p <= prev, "non-increasing in rival bid");
            prev = p;
        }
        // degenerate inputs
        assert_eq!(m.landing_probability(0, gross, 0), 0.0);
        assert_eq!(m.landing_probability(1_000, 0, 0), 0.0);
        // beating a tiny rival is near market share
        assert!(m.landing_probability(ETH / 100, ETH / 50, 1_000_000) > 0.9 * m.market_share());
    }

    #[test]
    fn expected_profit_formula_and_sign() {
        let m = AuctionModel::default();
        let (gross, gas) = (ETH / 50, ETH / 1000);
        let bid = AuctionModel::bid_wei_for_bps(gross, 7_000);
        let p = m.landing_probability(bid, gross, 0);
        let e = m.expected_landed_profit(bid, gross, gas, 0);
        let net = gross as f64 - bid as f64 - gas as f64;
        assert!((e - p * net).abs() < 1e-3 * e.abs().max(1.0));
        assert!(e > 0.0);
        // bid that leaves a loss has negative expectation
        let e_loss = m.expected_landed_profit(gross, gross, gas, 0);
        assert!(e_loss < 0.0);
    }

    #[test]
    fn optimal_bid_is_grid_argmax_in_range_and_net_positive() {
        let m = AuctionModel::default();
        assert_eq!(BID_GRID_POINTS, 996);
        let gross = ETH / 25; // 0.04 ETH
        let gas = ETH / 500;
        let best = m.optimal_bid_bps(gross, gas, 0);
        println!(
            "auction: gross 0.04 ETH, gas 0.002 ETH, no rival seen -> optimal bid {best} bps, P(land) {:.3}",
            m.landing_probability(AuctionModel::bid_wei_for_bps(gross, best), gross, 0)
        );
        assert!((BID_BPS_MIN..=BID_BPS_MAX).contains(&best), "best bps {best}");
        let bid = AuctionModel::bid_wei_for_bps(gross, best);
        assert!(bid + gas < gross, "net profit must be > 0");
        // brute-force argmax over the whole grid
        let mut arg = 0u16;
        let mut top = f64::NEG_INFINITY;
        let mut bps = BID_BPS_MIN;
        while bps <= BID_BPS_MAX {
            let b = AuctionModel::bid_wei_for_bps(gross, bps);
            if b + gas < gross {
                let e = m.expected_landed_profit(b, gross, gas, 0);
                if e > top {
                    top = e;
                    arg = bps;
                }
            }
            bps += BID_BPS_STEP;
        }
        assert_eq!(best, arg);
        // the optimum is strictly better than naive bidding everything
        let e_best = m.expected_landed_profit(bid, gross, gas, 0);
        let e_max = m.expected_landed_profit(AuctionModel::bid_wei_for_bps(gross, 9_900), gross, gas, 0);
        assert!(e_best >= e_max);
    }

    #[test]
    fn optimal_bid_never_yields_non_positive_net_profit() {
        let m = AuctionModel::default();
        let mut checked = 0;
        for gross_milli in [1u128, 2, 5, 10, 20, 50, 100, 500, 1000, 5000] {
            let gross = ETH * gross_milli / 10_000; // 0.0001 .. 0.5 ETH
            for gas_frac in [0u128, 1, 10, 30, 60, 90, 99, 100, 150] {
                let gas = gross * gas_frac / 100;
                for rival in [0u128, gross / 3, gross, gross * 2] {
                    let bps = m.optimal_bid_bps(gross, gas, rival);
                    checked += 1;
                    if bps == NO_PROFITABLE_BID_BPS {
                        // allowed only if even the lowest grid bid leaves no profit
                        let lo = AuctionModel::bid_wei_for_bps(gross, BID_BPS_MIN);
                        assert!(lo + gas >= gross || gross == 0, "missed a profitable bid: gross {gross} gas {gas}");
                    } else {
                        assert!((BID_BPS_MIN..=BID_BPS_MAX).contains(&bps));
                        let bid = AuctionModel::bid_wei_for_bps(gross, bps);
                        assert!(bid + gas < gross, "non-positive net: gross {gross} gas {gas} bps {bps}");
                    }
                }
            }
        }
        assert_eq!(checked, 10 * 9 * 4);
        assert_eq!(m.optimal_bid_bps(0, 0, 0), NO_PROFITABLE_BID_BPS);
        assert_eq!(m.optimal_bid_bps(ETH / 100, ETH / 100, 0), NO_PROFITABLE_BID_BPS, "gross == gas is not profitable");
        // when gas eats most profit only low bids stay feasible
        let gross = ETH / 100;
        let gas = gross * 60 / 100;
        let bps = m.optimal_bid_bps(gross, gas, 0);
        assert!(bps == NO_PROFITABLE_BID_BPS || bps < 4_000 + BID_BPS_MIN, "bps {bps}");
    }

    #[test]
    fn higher_rival_pressure_never_lowers_the_optimal_bid() {
        let m = AuctionModel::default();
        let (gross, gas) = (ETH / 20, ETH / 1000);
        let mut prev = 0u16;
        for rival_bps in [500u128, 2_000, 4_000, 6_000, 8_000, 9_500] {
            let rival = gross * rival_bps / 10_000;
            let b = m.optimal_bid_bps(gross, gas, rival);
            assert!(b >= prev, "optimal bid must not fall as the rival bids more: {b} < {prev}");
            prev = b;
        }
        assert!(prev > BID_BPS_MIN, "strong rivals push the bid above the floor of the grid");
    }

    #[test]
    fn tuner_learns_market_share_online() {
        let mut m = AuctionModel::default();
        let s0 = m.market_share();
        // blocks keep being built by builders we do not reach
        for _ in 0..100 {
            m.observe(&BidOutcome { bid_wei: ETH / 100, gross_profit_wei: ETH / 50, observed_rival_wei: 0, built_by_our_builders: false, landed: false });
        }
        let s_low = m.market_share();
        assert!(s_low < s0 - 0.2, "share fell: {s0} -> {s_low}");
        // now blocks are built by our builders
        for _ in 0..600 {
            m.observe(&BidOutcome { bid_wei: ETH / 100, gross_profit_wei: ETH / 50, observed_rival_wei: 0, built_by_our_builders: true, landed: true });
        }
        assert!(m.market_share() > 0.9, "share recovered: {}", m.market_share());
        assert_eq!(m.observations(), 700);
    }

    #[test]
    fn tuner_raises_bids_after_contested_misses_and_lowers_after_wins() {
        let (gross, gas) = (ETH / 20, ETH / 1000);
        let mut miss = AuctionModel::default();
        let before = miss.optimal_bid_bps(gross, gas, 0);
        let rf0 = miss.rival_frac();
        for _ in 0..200 {
            let bid = AuctionModel::bid_wei_for_bps(gross, 7_000);
            miss.observe(&BidOutcome { bid_wei: bid, gross_profit_wei: gross, observed_rival_wei: 0, built_by_our_builders: true, landed: false });
        }
        assert!(miss.rival_frac() > rf0, "rival_frac rose after misses");
        assert!(miss.optimal_bid_bps(gross, gas, 0) >= before);

        let mut win = AuctionModel::default();
        let rf0 = win.rival_frac();
        for _ in 0..200 {
            let bid = AuctionModel::bid_wei_for_bps(gross, 5_500);
            win.observe(&BidOutcome { bid_wei: bid, gross_profit_wei: gross, observed_rival_wei: 0, built_by_our_builders: true, landed: true });
        }
        assert!(win.rival_frac() < rf0, "rival_frac fell after wins at a low bid");
        assert!(win.optimal_bid_bps(gross, gas, 0) <= before);
    }

    #[test]
    fn model_stays_finite_and_bounded_under_adversarial_outcomes() {
        let mut m = AuctionModel::default();
        for i in 0..20_000u64 {
            let landed = i % 3 == 0;
            m.observe(&BidOutcome {
                bid_wei: 1 + (i as u128 % 7) * ETH / 100,
                gross_profit_wei: (i as u128 % 5) * ETH / 10,
                observed_rival_wei: if i % 11 == 0 { ETH / 100 } else { 0 },
                built_by_our_builders: landed || i % 2 == 0,
                landed,
            });
        }
        assert!(m.rival_frac() >= 0.05 && m.rival_frac() <= 0.995);
        let s = m.market_share();
        assert!(s.is_finite() && (0.0..=1.0).contains(&s));
        assert!(m.landing_probability(ETH / 100, ETH / 50, 0).is_finite());
    }

    #[test]
    fn optimal_bid_in_range_bids_competitively_on_small_margin_live_backruns() {
        let m = AuctionModel::default().with_rival_frac(0.85);
        // Realistic live backrun: gross 0.000152 ETH, gas 0.000100 ETH -> net surplus 0.000052 ETH (~34% of gross).
        // Old optimal_bid_bps returned 0 (clamped to 100 bps = 3% of surplus); optimal_bid_bps_in_range bids ~85-92% of surplus.
        let gross = 152_000_000_000_000u128;
        let gas = 100_000_000_000_000u128;
        let bps = m.optimal_bid_bps_in_range(gross, gas, 0, 100, 9_200);
        assert!((2_500..=3_350).contains(&bps), "expected competitive bid on net surplus, got {bps} bps");
        let bid = AuctionModel::bid_wei_for_bps(gross, bps);
        assert!(bid + gas < gross, "net profit must remain strictly positive");
        // High-margin arb stays high inside [100..=9200].
        let bps_hi = m.optimal_bid_bps_in_range(ETH / 25, ETH / 500, 0, 100, 9_200);
        assert!((7_500..=9_200).contains(&bps_hi), "high-margin bid {bps_hi}");
        // Unprofitable (gross <= gas) returns NO_PROFITABLE_BID_BPS (0).
        assert_eq!(m.optimal_bid_bps_in_range(gas, gas, 0, 100, 9_200), NO_PROFITABLE_BID_BPS);
        assert_eq!(m.optimal_bid_bps_in_range(gas - 1, gas, 0, 100, 9_200), NO_PROFITABLE_BID_BPS);
    }

    #[test]
    fn phantom_tob_first_cycle_sig_suppresses_rotating_stacked_tails() {
        use crate::landing::live_loop::PhantomTobCache;
        use crate::types::{PlannedRoute, SwapStep};
        use alloy_primitives::{Address, U256};
        let mut r1 = PlannedRoute::default();
        r1.step_count = 4;
        r1.steps[0] = SwapStep { pool: Address::repeat_byte(0x11), ..SwapStep::default() };
        r1.steps[1] = SwapStep { pool: Address::repeat_byte(0x22), ..SwapStep::default() };
        r1.steps[2] = SwapStep { pool: Address::repeat_byte(0x33), amount_override: U256::from(100u64), ..SwapStep::default() };
        r1.steps[3] = SwapStep { pool: Address::repeat_byte(0x44), ..SwapStep::default() };

        let mut r2 = r1;
        r2.steps[2].pool = Address::repeat_byte(0x55);
        r2.steps[3].pool = Address::repeat_byte(0x66);

        assert_ne!(PhantomTobCache::route_sig(&r1), PhantomTobCache::route_sig(&r2));
        assert_eq!(PhantomTobCache::first_cycle_sig(&r1), PhantomTobCache::first_cycle_sig(&r2));

        let mut cache = PhantomTobCache::new();
        let fsig = PhantomTobCache::first_cycle_sig(&r1);
        cache.insert_first_cycle_with_ttl(fsig, &r1, 100, 50);
        assert!(cache.is_suppressed(PhantomTobCache::first_cycle_sig(&r2), 110));
        // Touching only trailing pool does not invalidate first-cycle entry even after TTL.
        assert_eq!(cache.invalidate_pools_after_ttl(&[Address::repeat_byte(0x33)], 200), 0);
        // Touching first-cycle pool invalidates it after TTL.
        assert_eq!(cache.invalidate_pools_after_ttl(&[Address::repeat_byte(0x11)], 200), 1);
    }

    #[test]
    fn auction_model_is_copy_and_serde_roundtrips() {
        fn assert_copy<T: Copy + Clone + serde::Serialize + serde::de::DeserializeOwned>() {}
        assert_copy::<AuctionModel>();
        let mut m = AuctionModel::default();
        m.observe(&BidOutcome { bid_wei: ETH / 100, gross_profit_wei: ETH / 50, observed_rival_wei: 0, built_by_our_builders: true, landed: false });
        let j = serde_json::to_string(&m).unwrap();
        let back: AuctionModel = serde_json::from_str(&j).unwrap();
        assert_eq!(m, back);
        let copy = m;
        assert_eq!(copy, m);
    }

    // ------------------------------------------------------------ safety tests

    #[test]
    fn happy_path_authorizes_and_tracks_pending() {
        let dir = TempDir::new("ok");
        let mut g = guard(&dir, SendMode::Live);
        let p = g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap();
        assert_eq!(p.target_block(), 101);
        assert!(p.is_live() && p.require_live().is_ok());
        assert_eq!(p.bundle_id(), 1);
        assert_eq!(g.pending(), 1);
        assert_eq!(g.authorized_total(), 1);
        g.finish_bundle(p);
        assert_eq!(g.pending(), 0);
        assert_eq!(g.denied_total(), 0);
    }

    #[test]
    fn denial_kill_switch_atomic() {
        let dir = TempDir::new("katomic");
        let mut g = guard(&dir, SendMode::Live);
        let handle = g.kill_handle();
        handle.store(true, Ordering::SeqCst);
        let d = g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap_err();
        assert_eq!(d, GuardDenial::KillSwitchAtomic);
        assert_eq!(d.code(), "kill_switch_atomic");
        assert_eq!(g.pending(), 0);
        assert_eq!(g.denied_total(), 1);
        g.reset_kill();
        assert!(g.authorize_send(T0, &intent(100), &good_sim(101)).is_ok());
    }

    #[test]
    fn denial_kill_switch_file_checked_every_time() {
        let dir = TempDir::new("kfile");
        let mut g = guard(&dir, SendMode::Live);
        let p = g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap();
        g.finish_bundle(p);
        let kill = dir.path().join(KILL_FILE_NAME);
        std::fs::write(&kill, b"").unwrap();
        assert_eq!(g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap_err(), GuardDenial::KillSwitchFile);
        assert_eq!(g.check_kill(), Err(GuardDenial::KillSwitchFile));
        std::fs::remove_file(&kill).unwrap();
        assert!(g.check_kill().is_ok(), "removing the file lifts the switch (no cached state)");
        assert!(g.authorize_send(T0, &intent(100), &good_sim(101)).is_ok());
    }

    #[test]
    fn kill_switch_unreadable_path_fails_closed() {
        let dir = TempDir::new("kclosed");
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let mut cfg = SafetyConfig::new(dir.path(), SendMode::Live);
        cfg.kill_file = blocker.join(KILL_FILE_NAME); // parent is a regular file => ENOTDIR
        let mut g = SafetyGuard::new(cfg);
        assert_eq!(g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap_err(), GuardDenial::KillSwitchFileUnreadable);
    }

    #[test]
    fn denial_daily_loss_cap_breach_and_exact_boundary() {
        let dir = TempDir::new("loss");
        let mut g = guard(&dir, SendMode::Live);
        let cap = g.config().max_daily_loss_wei as i128;
        g.record_realized_pnl(T0, -(cap - 1));
        assert!(!g.daily_loss_breached());
        let p = g.authorize_send(T0 + 10, &intent(100), &good_sim(101)).unwrap();
        g.finish_bundle(p);
        g.record_realized_pnl(T0 + 20, -1); // pnl == -cap exactly: refuse (<=)
        assert!(g.daily_loss_breached());
        match g.authorize_send(T0 + 30, &intent(100), &good_sim(101)).unwrap_err() {
            GuardDenial::DailyLossCapBreached { realized_pnl_wei, cap_wei } => {
                assert_eq!(realized_pnl_wei, -cap);
                assert_eq!(cap_wei as i128, cap);
            }
            other => panic!("wrong denial {other:?}"),
        }
        // profits within the day can restore headroom
        g.record_realized_pnl(T0 + 40, 5);
        assert!(g.authorize_send(T0 + 50, &intent(100), &good_sim(101)).is_ok());
    }

    #[test]
    fn daily_loss_resets_on_utc_day_rollover() {
        let dir = TempDir::new("roll");
        let mut g = guard(&dir, SendMode::Live);
        let cap = g.config().max_daily_loss_wei as i128;
        g.record_realized_pnl(T0, -cap - 1);
        assert!(g.authorize_send(T0 + 5, &intent(100), &good_sim(101)).is_err());
        assert!(g.authorize_send(T0 + DAY, &intent(100), &good_sim(101)).is_ok(), "new UTC day, new budget");
        assert_eq!(g.daily_realized_pnl_wei(), 0);
        assert_eq!(g.daily_day(), utc_day(T0) + 1);
    }

    #[test]
    fn denial_simulation_gate_every_branch() {
        let dir = TempDir::new("sim");
        let mut g = guard(&dir, SendMode::Live);
        let i = intent(100);
        let mut s = good_sim(101);
        s.sim_ok = false;
        assert_eq!(g.authorize_send(T0, &i, &s).unwrap_err(), GuardDenial::SimNotOk);
        let mut s = good_sim(101);
        s.net_profit_wei = 0;
        assert_eq!(g.authorize_send(T0, &i, &s).unwrap_err(), GuardDenial::SimNonPositiveProfit { net_profit_wei: 0 });
        s.net_profit_wei = -5;
        assert_eq!(g.authorize_send(T0, &i, &s).unwrap_err(), GuardDenial::SimNonPositiveProfit { net_profit_wei: -5 });
        let mut s = good_sim(101);
        s.gas_used = 0;
        assert_eq!(g.authorize_send(T0, &i, &s).unwrap_err(), GuardDenial::SimZeroGas);
        let mut s = good_sim(101);
        s.executor_has_profit_guard = false;
        assert_eq!(g.authorize_send(T0, &i, &s).unwrap_err(), GuardDenial::NoExecutorProfitGuard);
        assert_eq!(g.pending(), 0, "denials never reserve a slot");
        assert_eq!(g.denied_total(), 5);
    }

    #[test]
    fn denial_stale_and_mismatched_target_block() {
        let dir = TempDir::new("stale");
        let mut g = guard(&dir, SendMode::Live);
        // sim ran for block 100 but the chain head is already 100 -> target 101 intent, stale sim
        let e = g.authorize_send(T0, &intent(100), &good_sim(100)).unwrap_err();
        assert!(matches!(e, GuardDenial::StaleTargetBlock { sim_target: 100, bundle_target: 101, head: 100 }));
        // bundle target already mined
        let mut i = intent(100);
        i.target_block = 100;
        let e = g.authorize_send(T0, &i, &good_sim(100)).unwrap_err();
        assert!(matches!(e, GuardDenial::StaleTargetBlock { .. }));
        // sim from an older block than the bundle target
        let e = g.authorize_send(T0, &intent(105), &good_sim(101)).unwrap_err();
        assert!(matches!(e, GuardDenial::StaleTargetBlock { .. }));
        assert_eq!(e.code(), "stale_target_block");
        // too far ahead
        let mut i = intent(100);
        i.target_block = 100 + MAX_TARGET_BLOCKS_AHEAD + 1;
        let e = g.authorize_send(T0, &i, &good_sim(i.target_block)).unwrap_err();
        assert!(matches!(e, GuardDenial::TargetTooFar { .. }));
        // head+2 is still fine
        let mut i = intent(100);
        i.target_block = 102;
        assert!(g.authorize_send(T0, &i, &good_sim(102)).is_ok());
    }

    #[test]
    fn denial_gas_caps() {
        let dir = TempDir::new("gas");
        let mut g = guard(&dir, SendMode::Live);
        let cap = g.config().max_gas_per_bundle;
        let mut s = good_sim(101);
        s.gas_used = cap + 1;
        assert_eq!(g.authorize_send(T0, &intent(100), &s).unwrap_err(), GuardDenial::GasCapExceeded { gas: cap + 1, cap });
        let mut i = intent(100);
        i.gas_limit = cap + 7;
        assert_eq!(g.authorize_send(T0, &i, &good_sim(101)).unwrap_err(), GuardDenial::GasCapExceeded { gas: cap + 7, cap });
        let mut i = intent(100);
        i.base_fee_wei = g.config().max_base_fee_wei + 1;
        assert!(matches!(g.authorize_send(T0, &i, &good_sim(101)).unwrap_err(), GuardDenial::BaseFeeTooHigh { .. }));
        let mut i = intent(100);
        i.max_fee_per_gas_wei = g.config().max_fee_per_gas_wei + 1;
        assert!(matches!(g.authorize_send(T0, &i, &good_sim(101)).unwrap_err(), GuardDenial::MaxFeeTooHigh { .. }));
        // exactly at the caps is allowed
        let mut i = intent(100);
        i.base_fee_wei = g.config().max_base_fee_wei;
        i.max_fee_per_gas_wei = g.config().max_fee_per_gas_wei;
        i.gas_limit = cap;
        let mut s = good_sim(101);
        s.gas_used = cap;
        assert!(g.authorize_send(T0, &i, &s).is_ok());
    }

    #[test]
    fn denial_bid_cap_and_pending_cap() {
        let dir = TempDir::new("pend");
        let mut cfg = SafetyConfig::new(dir.path(), SendMode::Live);
        cfg.max_pending_bundles = 3;
        let mut g = SafetyGuard::new(cfg);
        let mut s = good_sim(101);
        s.bid_wei = g.config().max_bid_wei + 1;
        assert!(matches!(g.authorize_send(T0, &intent(100), &s).unwrap_err(), GuardDenial::BidTooHigh { .. }));
        let mut permits = Vec::new();
        for _ in 0..3 {
            permits.push(g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap());
        }
        assert_eq!(g.pending(), 3);
        assert_eq!(
            g.authorize_send(T0, &intent(100), &good_sim(101)).unwrap_err(),
            GuardDenial::PendingCapReached { pending: 3, cap: 3 }
        );
        g.finish_bundle(permits.pop().unwrap());
        assert!(g.authorize_send(T0, &intent(100), &good_sim(101)).is_ok());
        // bundle ids are unique and increasing
        let ids: Vec<u64> = permits.iter().map(|p| p.bundle_id()).collect();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    #[should_panic(expected = "MAX_PENDING_BUNDLES")]
    fn config_cannot_exceed_max_pending_bundles() {
        let dir = TempDir::new("cfg");
        let mut cfg = SafetyConfig::new(dir.path(), SendMode::Live);
        cfg.max_pending_bundles = crate::limits::MAX_PENDING_BUNDLES + 1;
        let _ = SafetyGuard::new(cfg);
    }

    #[test]
    fn guard_denial_codes_are_unique() {
        let all = [
            GuardDenial::KillSwitchAtomic,
            GuardDenial::KillSwitchFile,
            GuardDenial::KillSwitchFileUnreadable,
            GuardDenial::DailyLossCapBreached { realized_pnl_wei: 0, cap_wei: 1 },
            GuardDenial::SimNotOk,
            GuardDenial::SimNonPositiveProfit { net_profit_wei: 0 },
            GuardDenial::SimZeroGas,
            GuardDenial::NoExecutorProfitGuard,
            GuardDenial::StaleTargetBlock { sim_target: 1, bundle_target: 2, head: 1 },
            GuardDenial::TargetTooFar { bundle_target: 9, head: 1 },
            GuardDenial::BaseFeeTooHigh { base_fee_wei: 2, cap_wei: 1 },
            GuardDenial::MaxFeeTooHigh { max_fee_wei: 2, cap_wei: 1 },
            GuardDenial::GasCapExceeded { gas: 2, cap: 1 },
            GuardDenial::BidTooHigh { bid_wei: 2, cap_wei: 1 },
            GuardDenial::PendingCapReached { pending: 1, cap: 1 },
            GuardDenial::DryRunMode,
            GuardDenial::PermitMismatch,
        ];
        let mut codes: Vec<&str> = all.iter().map(|d| d.code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
        assert!(all.iter().all(|d| !d.to_string().is_empty()));
    }

    // ------------------------------------------------------------ ledger tests

    fn receipt(ts: u64, id: u64, pre: (u128, u128), post: (u128, u128)) -> LedgerRecord {
        LedgerRecord::receipt_confirmed(ts, id, 1_000 + id, B256::repeat_byte(id as u8), true, 250_000, 3_000_000_000, 4 * ETH / 1000, pre.0, pre.1, post.0, post.1)
    }

    fn submitted(ts: u64, id: u64, est: i128) -> LedgerRecord {
        LedgerRecord::bundle_submitted(ts, id, 1_000 + id, Some("0xabc".into()), &[B256::repeat_byte(id as u8)], 4 * ETH / 1000, est, 2, true)
    }

    #[test]
    fn ledger_real_pnl_comes_only_from_receipts() {
        let dir = TempDir::new("pnl");
        let mut l = Ledger::open(dir.path()).unwrap();
        assert_eq!(l.stats().records, 0);
        // a huge simulated estimate must never show up as PnL
        l.append(&submitted(T0, 1, 5 * ETH as i128)).unwrap();
        assert_eq!(l.lifetime_real_pnl_wei(), 0);
        assert_eq!(l.daily_realized_pnl_wei(T0), 0);
        assert_eq!(l.stats().estimated_submitted_profit_wei, 5 * ETH as i128);
        // receipt: ETH 1.000 -> 0.9990 (gas) and WETH 0 -> 0.0105 => net +0.0095 ETH
        let r = receipt(T0 + 12, 1, (ETH, 0), (ETH - ETH / 1000, 105 * ETH / 10_000));
        l.append(&r).unwrap();
        let expect = (ETH - ETH / 1000 + 105 * ETH / 10_000) as i128 - ETH as i128;
        assert_eq!(expect, 95 * ETH as i128 / 10_000);
        assert_eq!(l.lifetime_real_pnl_wei(), expect);
        assert_eq!(l.daily_realized_pnl_wei(T0 + 20), expect);
        let st = l.stats();
        assert_eq!((st.submitted, st.confirmed, st.wins, st.losses), (1, 1, 1, 0));
        assert_eq!(st.lifetime_gas_paid_wei, 250_000 * 3_000_000_000);
        assert_eq!(st.lifetime_coinbase_bid_wei, 4 * ETH / 1000);
        // a losing receipt (reverted tx paid gas) counts as a loss
        let lose = LedgerRecord::receipt_confirmed(T0 + 30, 2, 1_002, B256::repeat_byte(2), false, 100_000, 3_000_000_000, 0, ETH, 0, ETH - 300_000_000_000_000, 0);
        l.append(&lose).unwrap();
        assert_eq!(l.stats().losses, 1);
        assert_eq!(l.lifetime_real_pnl_wei(), expect - 300_000_000_000_000);
        // misses and safety trips change counters but never PnL
        l.append(&LedgerRecord::BundleMissed { ts_secs: T0 + 40, bundle_id: 3, target_block: 1_003, reason: MissReason::RivalWon, winner: Some("rival".into()) }).unwrap();
        l.append(&LedgerRecord::safety_trip(T0 + 41, "daily_loss_cap", "realized -1 wei")).unwrap();
        assert_eq!((l.stats().missed, l.stats().safety_trips), (1, 1));
        assert_eq!(l.lifetime_real_pnl_wei(), expect - 300_000_000_000_000);
    }

    #[test]
    fn ledger_reload_restores_daily_pnl_and_lifetime_stats() {
        let dir = TempDir::new("reload");
        let (day_pnl, life, stats_before);
        {
            let mut l = Ledger::open(dir.path()).unwrap();
            // yesterday: +0.2 ETH
            l.append(&receipt(T0 - DAY, 1, (ETH, 0), (ETH + 2 * ETH / 10, 0))).unwrap();
            // today: -0.03 then +0.01
            l.append(&submitted(T0, 2, 1)).unwrap();
            l.append(&receipt(T0 + 5, 2, (ETH, 0), (ETH - 3 * ETH / 100, 0))).unwrap();
            l.append(&receipt(T0 + 9, 3, (ETH, 0), (ETH + ETH / 100, 0))).unwrap();
            day_pnl = l.daily_realized_pnl_wei(T0 + 10);
            life = l.lifetime_real_pnl_wei();
            stats_before = *l.stats();
        }
        assert_eq!(day_pnl, -(2 * ETH as i128 / 100));
        assert_eq!(life, 2 * ETH as i128 / 10 - 2 * ETH as i128 / 100);
        let l = Ledger::open(dir.path()).unwrap();
        assert_eq!(*l.stats(), stats_before, "replay reproduces the exact stats");
        assert_eq!(l.daily_realized_pnl_wei(T0 + 100), day_pnl);
        assert_eq!(l.lifetime_real_pnl_wei(), life);
        assert_eq!(l.daily_realized_pnl_wei(T0 + DAY), 0, "next UTC day starts at zero");
        assert_eq!(l.stats().unresolved(), 0, "1 submitted, 3 receipts: unresolved saturates at zero");
    }

    #[test]
    fn ledger_restart_keeps_the_daily_loss_cap_armed() {
        let dir = TempDir::new("cap");
        let cap = SafetyConfig::new(dir.path(), SendMode::Live).max_daily_loss_wei as i128;
        {
            let mut l = Ledger::open(dir.path()).unwrap();
            l.append(&receipt(T0 + 1, 1, (ETH, 0), ((ETH as i128 - cap - 1) as u128, 0))).unwrap();
        }
        // process restarts: fresh guard restored from the ledger
        let l = Ledger::open(dir.path()).unwrap();
        let mut g = guard(&dir, SendMode::Live);
        g.restore_daily(utc_day(T0 + 60), l.daily_realized_pnl_wei(T0 + 60));
        assert!(g.daily_loss_breached());
        assert!(matches!(
            g.authorize_send(T0 + 60, &intent(100), &good_sim(101)).unwrap_err(),
            GuardDenial::DailyLossCapBreached { .. }
        ));
        // ...and the next UTC day it is open again
        let mut g2 = guard(&dir, SendMode::Live);
        g2.restore_daily(utc_day(T0 + DAY), l.daily_realized_pnl_wei(T0 + DAY));
        assert!(g2.authorize_send(T0 + DAY, &intent(100), &good_sim(101)).is_ok());
    }

    #[test]
    fn ledger_survives_torn_final_line_and_garbage() {
        let dir = TempDir::new("torn");
        {
            let mut l = Ledger::open(dir.path()).unwrap();
            l.append(&receipt(T0, 1, (ETH, 0), (ETH + 1_000, 0))).unwrap();
        }
        let path = dir.path().join(LEDGER_FILE_NAME);
        // crash mid-write: partial JSON with no trailing newline, after some garbage
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"not json at all\n{\"event\":\"receipt_confirmed\",\"ts_secs\":").unwrap();
        drop(f);
        let mut l = Ledger::open(dir.path()).unwrap();
        assert_eq!(l.stats().malformed_lines, 2);
        assert_eq!(l.lifetime_real_pnl_wei(), 1_000, "good records intact");
        // next append starts on a fresh line and is readable after another restart
        l.append(&receipt(T0 + 1, 2, (ETH, 0), (ETH + 500, 0))).unwrap();
        drop(l);
        let l = Ledger::open(dir.path()).unwrap();
        assert_eq!(l.lifetime_real_pnl_wei(), 1_500);
        assert_eq!(l.stats().confirmed, 2);
        assert_eq!(l.stats().malformed_lines, 2);
    }

    #[test]
    fn ledger_recomputes_pnl_from_balances_ignoring_a_forged_field() {
        let dir = TempDir::new("forge");
        let mut rec = receipt(T0, 1, (ETH, 0), (ETH - 10, 0));
        if let LedgerRecord::ReceiptConfirmed { real_pnl_wei, .. } = &mut rec {
            *real_pnl_wei = 999 * ETH as i128; // forged
        }
        let path = dir.path().join(LEDGER_FILE_NAME);
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&rec).unwrap())).unwrap();
        let l = Ledger::open(dir.path()).unwrap();
        assert_eq!(l.lifetime_real_pnl_wei(), -10);
        assert_eq!(l.stats().inconsistent_records, 1);
    }

    #[test]
    fn ledger_lines_are_human_auditable_jsonl_with_string_wei() {
        let dir = TempDir::new("jsonl");
        let mut l = Ledger::open(dir.path()).unwrap();
        l.append(&submitted(T0, 1, -5)).unwrap();
        l.append(&receipt(T0 + 1, 1, (ETH, 7), (ETH, 9))).unwrap();
        let text = std::fs::read_to_string(l.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let a: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let b: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(a["event"], "bundle_submitted");
        assert_eq!(a["estimated_net_profit_wei"], "-5");
        assert_eq!(b["event"], "receipt_confirmed");
        assert_eq!(b["real_pnl_wei"], "2");
        assert_eq!(b["pre_eth_wei"], ETH.to_string());
        assert!(text.ends_with('\n'));
        for line in lines {
            assert!(line.len() < MAX_LEDGER_LINE_BYTES);
            assert!(!line.contains("MEV_KEY"));
        }
    }

    #[test]
    fn ledger_unresolved_and_oversize_guards() {
        let dir = TempDir::new("unres");
        let mut l = Ledger::open(dir.path()).unwrap();
        for id in 1..=4 {
            l.append(&submitted(T0, id, 1)).unwrap();
        }
        l.append(&receipt(T0 + 1, 1, (ETH, 0), (ETH + 1, 0))).unwrap();
        l.append(&LedgerRecord::BundleMissed { ts_secs: T0 + 2, bundle_id: 2, target_block: 1_002, reason: MissReason::NotIncluded, winner: None }).unwrap();
        assert_eq!(l.stats().unresolved(), 2);
        // a detail string cannot blow the line cap
        let big = "x".repeat(10_000);
        let rec = LedgerRecord::safety_trip(T0, "test", &big);
        if let LedgerRecord::SafetyTrip { detail, .. } = &rec {
            assert!(detail.len() <= MAX_DETAIL_BYTES);
        }
        l.append(&rec).unwrap();
        // too many txs in a submitted record is a programming error
        let r = std::panic::catch_unwind(|| {
            let hs = [B256::ZERO; crate::limits::MAX_CALLS_PER_PLAN + 1];
            LedgerRecord::bundle_submitted(0, 1, 1, None, &hs, 0, 0, 0, false)
        });
        assert!(r.is_err());
    }

    #[test]
    fn end_to_end_guard_ledger_auction_flow() {
        // plan -> bid -> guard -> ledger -> receipt -> guard daily pnl -> auction feedback
        let dir = TempDir::new("e2e");
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut g = guard(&dir, SendMode::DryRun);
        let mut model = AuctionModel::default();
        let (gross, gas) = (ETH / 40, ETH / 1000);
        let bps = model.optimal_bid_bps(gross, gas, 0);
        assert_ne!(bps, NO_PROFITABLE_BID_BPS);
        let bid = AuctionModel::bid_wei_for_bps(gross, bps);
        let sim = SimVerification {
            target_block: 501,
            sim_ok: true,
            net_profit_wei: (gross - bid - gas) as i128,
            gas_used: 280_000,
            bid_wei: bid,
            executor_has_profit_guard: true,
        };
        let permit = g.authorize_send(T0, &intent(500), &sim).unwrap();
        ledger
            .append(&LedgerRecord::bundle_submitted(T0, permit.bundle_id(), 501, None, &[B256::repeat_byte(1)], bid, sim.net_profit_wei, 0, permit.is_live()))
            .unwrap();
        // the bundle landed: real receipt moves the real PnL and the daily guard
        let post = (ETH as i128 + sim.net_profit_wei) as u128;
        let rec = receipt(T0 + 12, permit.bundle_id(), (ETH, 0), (post, 0));
        ledger.append(&rec).unwrap();
        if let LedgerRecord::ReceiptConfirmed { real_pnl_wei, ts_secs, .. } = &rec {
            g.record_realized_pnl(*ts_secs, *real_pnl_wei);
        }
        g.finish_bundle(permit);
        model.observe(&BidOutcome { bid_wei: bid, gross_profit_wei: gross, observed_rival_wei: 0, built_by_our_builders: true, landed: true });
        assert_eq!(g.daily_realized_pnl_wei(), ledger.daily_realized_pnl_wei(T0 + 12));
        assert_eq!(ledger.lifetime_real_pnl_wei(), sim.net_profit_wei);
        assert_eq!(g.pending(), 0);
        assert_eq!(model.observations(), 1);
    }
}
