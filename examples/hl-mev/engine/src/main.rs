//! hl-mev CLI: backtest, dst, shadow, hip-shadow, pack subcommands.

use std::env;
use std::fs;
use std::process;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: hl-mev <backtest|dst|shadow|flash-shadow|lend-replay|hip-shadow|pack|wallet|deploy-executor|live|hl-eth-dst|hl-eth-shadow|hl-eth-live|core-evm-shadow|morpho-liq-live> [options]");
        process::exit(1);
    }
    // A custom RPC URL does not establish protected, ordered inclusion.
    // Keep this public example read-only until a bundle transport is configured.
    if args[2..].iter().any(|s| matches!(s.split('=').next(), Some("--send" | "--key-hex"))) {
        eprintln!("Read-only CLI: no private bundle transport is configured. Do not supply signing keys.");
        process::exit(2);
    }
    match args[1].as_str() {
        "backtest" => cmd_backtest(&args[2..]),
        "dst" => cmd_dst(&args[2..]),
        "shadow" => cmd_shadow(&args[2..]),
        "hip-shadow" => cmd_hip_shadow(&args[2..]),
        "pack" => cmd_pack(&args[2..]),
        "hl-eth-dst" => cmd_hl_eth_dst(&args[2..]),
        "wallet" => cmd_wallet(&args[2..]),
        "deploy-executor" => cmd_deploy_executor(&args[2..]),
        "flash-shadow" => cmd_flash_shadow(&args[2..]),
        "flash-live" => cmd_flash_live(&args[2..]),
        "lend-replay" => cmd_lend_replay(&args[2..]),
        "live" => cmd_live(&args[2..]),
        "hl-eth-shadow" => cmd_hl_eth_shadow(&args[2..]),
        "hl-eth-live" => cmd_hl_eth_live(&args[2..]),
        "core-evm-shadow" => cmd_core_evm_shadow(&args[2..]),
        "morpho-liq-live" => cmd_morpho_liq_live(&args[2..]),
        other => { eprintln!("Unknown command: {other}"); process::exit(1); }
    }
}

fn cmd_backtest(args: &[String]) {
    let mut scenarios_path = String::new();
    let mut params_path = String::new();
    let mut json_output = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scenarios" => { i += 1; scenarios_path = args[i].clone(); }
            "--params" => { i += 1; params_path = args[i].clone(); }
            "--json" => { json_output = true; }
            _ => {}
        }
        i += 1;
    }
    if scenarios_path.is_empty() {
        eprintln!("backtest: --scenarios required");
        process::exit(1);
    }
    let sd = fs::read_to_string(&scenarios_path).expect("read scenarios");
    let scenario: hl_mev::backtest::ScenarioFile = serde_json::from_str(&sd).expect("parse");
    let params = if params_path.is_empty() {
        hl_mev::strategy::StrategyParams::default()
    } else {
        serde_json::from_str(&fs::read_to_string(&params_path).expect("read")).expect("parse")
    };
    let m = hl_mev::backtest::run_backtest(&scenario, &params);
    if json_output {
        println!("{}", serde_json::to_string_pretty(&m).unwrap());
    } else {
        println!("=== HyperLiquid MEV Backtest ===");
        println!("blocks: {} (small={}, big={})", m.blocks, m.small_blocks, m.big_blocks);
        println!("opportunities: {}", m.opportunities);
        println!("trades: attempted={} won={} rate={:.2}%", m.trades_attempted, m.trades_won, m.win_rate*100.0);
        println!("gross_pnl_usd: {:.4}", m.gross_pnl_usd);
        println!("gas_cost_usd: {:.4}", m.gas_cost_usd);
        println!("pga_tip_usd: {:.4}", m.pga_tip_usd);
        println!("revert_cost_usd: {:.4}", m.revert_cost_usd);
        println!("hypercore_fee_usd: {:.4}", m.hypercore_fee_usd);
        println!("net_pnl_usd: {:.4}", m.net_pnl_usd);
        println!("net_pnl_hype: {:.6}", m.net_pnl_hype);
        println!("sharpe: {:.4}", m.sharpe_ratio);
        println!("max_drawdown_usd: {:.4}", m.max_drawdown_usd);
        println!("evm_only_pnl: {:.4}", m.evm_only_pnl_usd);
        println!("cross_domain_pnl: {:.4}", m.cross_domain_pnl_usd);
        println!("p50_plan_us: {}", m.p50_plan_us);
        println!("p99_plan_us: {}", m.p99_plan_us);
    }
}

fn cmd_dst(args: &[String]) {
    let mut seeds = 25usize;
    let mut ticks = 500usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seeds" => { i += 1; seeds = args[i].parse().unwrap(); }
            "--ticks" => { i += 1; ticks = args[i].parse().unwrap(); }
            _ => {}
        }
        i += 1;
    }
    let cfg = hl_mev::dst::hl_dst::DstConfig { seeds, ticks, ..Default::default() };
    println!("DST: {} seeds x {} ticks", seeds, ticks);
    let (reports, digest) = hl_mev::dst::hl_dst::run_dst(&cfg);
    let (mut opps, mut plans, mut rpc, mut reorgs, mut viol) = (0u64,0u64,0u64,0u64,0u64);
    for r in &reports { opps += r.opportunities_found; plans += r.plans_executed; rpc += r.rpc_timeouts; reorgs += r.reorgs; viol += r.invariant_violations; }
    println!("opportunities={} plans={} rpc_timeouts={} reorgs={} violations={}", opps, plans, rpc, reorgs, viol);
    println!("digest: 0x{:016x}", digest);
    assert_eq!(viol, 0, "violations!");
}

fn cmd_shadow(args: &[String]) {
    let mut rpc = "https://rpc.hyperliquid.xyz/evm".to_string();
    let mut blocks = 10usize;
    let mut data_dir = "/tmp/hl_shadow".to_string();
    let mut params_path = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc" => { i += 1; rpc = args[i].clone(); }
            "--blocks" => { i += 1; blocks = args[i].parse().unwrap(); }
            "--data" => { i += 1; data_dir = args[i].clone(); }
            "--params" => { i += 1; params_path = args[i].clone(); }
            _ => {}
        }
        i += 1;
    }
    fs::create_dir_all(&data_dir).ok();
    let params = if params_path.is_empty() { hl_mev::strategy::StrategyParams::default() }
    else { serde_json::from_str(&fs::read_to_string(&params_path).unwrap()).unwrap() };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let metrics = rt.block_on(hl_mev::live::run_shadow(&rpc, blocks, &data_dir, &params));
    println!("shadow: {} blocks, {} opps", metrics.len(), metrics.iter().map(|m| m.opportunities).sum::<usize>());
}

fn cmd_pack(args: &[String]) {
    let mut dd = "/tmp/hl_mainnet_data".to_string();
    let mut oe = String::new();
    let mut oh = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => { i += 1; dd = args[i].clone(); }
            "--out-eval" => { i += 1; oe = args[i].clone(); }
            "--out-holdout" => { i += 1; oh = args[i].clone(); }
            _ => {}
        }
        i += 1;
    }
    if oe.is_empty() || oh.is_empty() { eprintln!("pack: --out-eval and --out-holdout required"); process::exit(1); }
    let read_json = |name: &str| -> serde_json::Value {
        let s = fs::read_to_string(format!("{dd}/{name}")).unwrap_or_else(|e| panic!("{name}: {e}"));
        serde_json::from_str(&s).unwrap_or_else(|e| panic!("{name}: {e}"))
    };
    let pools = read_json("pools.json");
    let be = read_json("blocks_eval.json");
    let bh = read_json("blocks_holdout.json");
    let pga = read_json("pga_calibration.json");
    let hc = read_json("hypercore.json");
    let nv = serde_json::Value::Null;
    let mk = |blks: &serde_json::Value| serde_json::json!({
        "snapshot_block": pools.get("snapshot_block").unwrap_or(&nv),
        "tokens": pools.get("tokens").unwrap_or(&nv),
        "pools": pools.get("pools").unwrap_or(&nv),
        "blocks": blks, "pga": pga, "hypercore": hc
    });
    fs::write(&oe, serde_json::to_string(&mk(&be)).unwrap()).expect("write eval");
    fs::write(&oh, serde_json::to_string(&mk(&bh)).unwrap()).expect("write holdout");
    println!("eval: {} blocks -> {}", be.as_array().map_or(0,|a|a.len()), oe);
    println!("holdout: {} blocks -> {}", bh.as_array().map_or(0,|a|a.len()), oh);
}

fn cmd_hl_eth_dst(args: &[String]) {
    let mut seeds = 25usize;
    let mut ticks = 500usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seeds" => { i += 1; seeds = args[i].parse().unwrap(); }
            "--ticks" => { i += 1; ticks = args[i].parse().unwrap(); }
            _ => {}
        }
        i += 1;
    }
    let cfg = hl_mev::cross_chain::types::CrossDstConfig { seeds, ticks, ..Default::default() };
    println!("Cross-chain DST: {} seeds x {} ticks", seeds, ticks);
    let (reports, digest) = hl_mev::cross_chain::dst::run_cross_dst(&cfg);
    let (mut opps, mut plans, mut reorgs, mut partials, mut viol) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for r in &reports {
        opps += r.opportunities_found;
        plans += r.plans_executed;
        reorgs += r.eth_reorgs;
        partials += r.partial_fills;
        viol += r.invariant_violations;
    }
    println!("opportunities={} plans={} eth_reorgs={} partial_fills={} violations={}", opps, plans, reorgs, partials, viol);
    println!("digest: 0x{:016x}", digest);
    assert_eq!(viol, 0, "violations!");
}

fn cmd_hl_eth_shadow(args: &[String]) {
    let mut eth_rpc = String::new();
    let mut ticks = 5usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--eth-rpc" => { i += 1; if i < args.len() { eth_rpc = args[i].clone(); } }
            "--ticks" => { i += 1; if i < args.len() { ticks = args[i].parse().unwrap_or(5); } }
            _ => {}
        }
        i += 1;
    }
    if eth_rpc.is_empty() {
        // Check MEV_RPC env var
        eth_rpc = env::var("MEV_RPC").unwrap_or_default();
    }
    if eth_rpc.is_empty() {
        eprintln!("hl-eth-shadow: --eth-rpc <url> required (or set MEV_RPC env var)");
        process::exit(1);
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let reports = rt.block_on(hl_mev::cross_chain::shadow::run_hl_eth_shadow(&eth_rpc, ticks));
    println!("hl-eth-shadow: {} ticks completed", reports.len());
}

fn cmd_hip_shadow(args: &[String]) {
    if !args.chunks(2).all(|kv| kv.len()==2 && matches!(kv[0].as_str(),"--rpc"|"--blocks")) {
        eprintln!("Usage: hl-mev hip-shadow [--rpc URL] [--blocks samples]");
        process::exit(2);
    }
    let rpc = arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".into());
    let blocks = arg_val(args, "--blocks").map_or(5, |v| v.parse().unwrap_or(0));
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    match rt.block_on(hl_mev::live::run_hip_shadow(&rpc, blocks)) {
        Ok(reports) => for r in reports { println!("{r}"); },
        Err(e) => { eprintln!("hip-shadow: {e}"); process::exit(1); }
    }
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn cmd_wallet(args: &[String]) {
    let rpc = arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".to_string());
    let addr_str = arg_val(args, "--address")
        .or_else(|| env::var("MEV_WALLET_ADDR").ok())
        .unwrap_or_else(|| "0x285198c1dbDF35C13415Ad55e979FC56437e7B0E".to_string());
    let addr: alloy_primitives::Address = addr_str.parse().expect("valid --address");
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    if let Err(e) = rt.block_on(hl_mev::live::executor::inspect_wallet(&rpc, addr)) {
        eprintln!("wallet error: {e}"); process::exit(1);
    }
}

fn cmd_deploy_executor(args: &[String]) {
    let rpc = arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".to_string());
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    if let Err(e) = rt.block_on(hl_mev::live::executor::deploy_executor(&rpc, None, false)) {
        eprintln!("deploy-executor error: {e}"); process::exit(1);
    }
}

fn cmd_live(args: &[String]) {
    let cfg = hl_mev::live::executor::LiveConfig {
        rpc: arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".to_string()),
        executor: arg_val(args, "--executor").and_then(|s| s.parse().ok()),
        key_hex: None,
        data_dir: arg_val(args, "--data-dir").unwrap_or_else(|| "/tmp/hl_live".to_string()),
        lookback_blocks: arg_val(args, "--lookback").and_then(|s| s.parse().ok()).unwrap_or(35),
        max_blocks: arg_val(args, "--blocks").and_then(|s| s.parse().ok()).unwrap_or(10),
        max_pools: arg_val(args, "--max-pools").and_then(|s| s.parse().ok()).unwrap_or(48),
        send: false,
        max_daily_loss_hype: arg_val(args, "--max-daily-loss-hype").and_then(|s| s.parse().ok()).unwrap_or(0.0),
        max_priority_gwei: arg_val(args, "--max-priority-gwei").and_then(|s| s.parse().ok()).unwrap_or(0.01),
    };
    let _ = fs::create_dir_all(&cfg.data_dir);
    let params = hl_mev::strategy::StrategyParams::default();
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    match rt.block_on(hl_mev::live::executor::run_live(&cfg, &params)) {
        Ok(sum) => println!("[hl-mev live] done: blocks={} pools={} opps={} verified_ok={} verified_revert={} sent={}",
            sum.blocks_seen, sum.pools_discovered, sum.opportunities, sum.verified_ok, sum.verified_revert, sum.txs_sent),
        Err(e) => { eprintln!("live error: {e}"); process::exit(1); }
    }
}

fn cmd_hl_eth_live(args: &[String]) {
    let cfg = hl_mev::cross_chain::coordinator::CrossLiveConfig {
        eth_rpc: arg_val(args, "--eth-rpc").or_else(|| env::var("MEV_RPC").ok())
            .filter(|url| !url.is_empty()).unwrap_or_else(|| {
                eprintln!("hl-eth-live: --eth-rpc <url> or MEV_RPC required");
                process::exit(2);
            }),
        hl_key_hex: None,
        data_dir: arg_val(args, "--data-dir").unwrap_or_else(|| "/tmp/hl_eth_live".to_string()),
        ticks: arg_val(args, "--ticks").and_then(|s| s.parse().ok()).unwrap_or(5),
        poll_ms: arg_val(args, "--poll-ms").and_then(|s| s.parse().ok()).unwrap_or(1000),
        send: false,
        leg_order: hl_mev::cross_chain::coordinator::LegOrder::EthFirst,
        max_notional_usd: arg_val(args, "--max-notional-usd").and_then(|s| s.parse().ok()).unwrap_or(5_000.0),
        max_net_delta_usd: arg_val(args, "--max-delta-usd").and_then(|s| s.parse().ok()).unwrap_or(10_000.0),
        max_daily_loss_usd: arg_val(args, "--max-daily-loss-usd").and_then(|s| s.parse().ok()).unwrap_or(250.0),
        min_net_profit_usd: arg_val(args, "--min-profit-usd").and_then(|s| s.parse().ok()).unwrap_or(2.0),
    };
    let _ = fs::create_dir_all(&cfg.data_dir);
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    match rt.block_on(hl_mev::cross_chain::coordinator::run_hl_eth_live(&cfg)) {
        Ok(sum) => println!("[hl-eth-live] done: ticks={} opps={} hl_orders={} best_basis_after_reserves=${:.2}",
            sum.ticks, sum.opportunities, sum.hl_orders_sent, sum.best_net_profit_usd),
        Err(e) => { eprintln!("hl-eth-live error: {e}"); process::exit(1); }
    }
}

fn cmd_flash_shadow(args: &[String]) {
    if args.iter().any(|a| a == "--executor") {
        eprintln!("flash-shadow is read-only and accepts no execution flags");
        process::exit(1);
    }
    let rpc = arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".to_string());
    let dir = arg_val(args, "--data-dir").unwrap_or_else(|| "/tmp/hl_shadow".to_string());
    let blocks = arg_val(args, "--blocks").map_or(10, |s| s.parse().expect("invalid --blocks"));
    let pools = arg_val(args, "--max-pools").map_or(48, |s| s.parse().expect("invalid --max-pools"));
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let seeds: Vec<alloy_primitives::Address> = arg_val(args, "--pool-file").map_or_else(Vec::new, |path| {
        let raw = fs::read(path).expect("read --pool-file");
        assert!(raw.len() <= 32 * 1024, "pool catalog too large");
        serde_json::from_slice(&raw).expect("expected a JSON array of pool addresses")
    });
    if let Err(e) = rt.block_on(hl_mev::live::observe::run(&rpc, std::path::Path::new(&dir), blocks, pools, &seeds)) {
        eprintln!("flash-shadow: {e}");
        process::exit(1);
    }
}



fn cmd_flash_live(args: &[String]) {
    let rpc = arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".to_string());
    let executor: alloy_primitives::Address = arg_val(args, "--executor")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| { eprintln!("flash-live: --executor <addr> required"); process::exit(2); });
    let dir = arg_val(args, "--data-dir").unwrap_or_else(|| "/home/hand/hl-live".to_string());
    let max_pools = arg_val(args, "--max-pools").and_then(|s| s.parse().ok()).unwrap_or(236);
    let send = arg_val(args, "--mode").map(|m| m.eq_ignore_ascii_case("send")).unwrap_or(false);
    let min_mult = arg_val(args, "--min-mult").and_then(|s| s.parse().ok()).unwrap_or(8);
    let min_profit_hype = arg_val(args, "--min-profit-hype").and_then(|s| s.parse().ok()).unwrap_or(0.0004);
    let max_priority_gwei = arg_val(args, "--max-priority-gwei").and_then(|s| s.parse().ok()).unwrap_or(0.30);
    let max_daily_loss_hype = arg_val(args, "--max-daily-loss-hype").and_then(|s| s.parse().ok()).unwrap_or(0.05);
    let ticks = arg_val(args, "--ticks").and_then(|s| s.parse().ok()).unwrap_or(0);
    let seeds: Vec<alloy_primitives::Address> = arg_val(args, "--pool-file").map_or_else(Vec::new, |path| {
        let raw = fs::read(path).expect("read --pool-file");
        assert!(raw.len() <= 32 * 1024, "pool catalog too large");
        serde_json::from_slice(&raw).expect("expected a JSON array of pool addresses")
    });
    let cfg = hl_mev::live::observe::FlashLiveConfig {
        rpc, executor, data_dir: dir, max_pools, seeds, send,
        min_mult, min_profit_hype, max_priority_gwei, max_daily_loss_hype, ticks,
    };
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    if let Err(e) = rt.block_on(hl_mev::live::observe::run_flash_live(&cfg)) {
        eprintln!("flash-live: {e}");
        process::exit(1);
    }
}

fn cmd_lend_replay(args: &[String]) {
    let mut url = None;
    let mut hash = None;
    let mut local = false;
    let mut catalog = None;
    let mut input = args.iter();
    while let Some(key) = input.next() {
        match key.as_str() {
            "--rpc" if url.is_none() => url = input.next(),
            "--tx" if hash.is_none() => hash = input.next().and_then(|s| s.parse().ok()),
            "--evm2" => local = true,
            "--pool-file" if catalog.is_none() => {
                catalog = input.next().and_then(|path| fs::read(path).ok()).filter(|v|v.len()<=32768)
                    .and_then(|v| serde_json::from_slice::<Vec<alloy_primitives::Address>>(&v).ok());
                if catalog.is_none() {eprintln!("invalid pool address file");process::exit(2);}
            }
            _ => { eprintln!("lend-replay accepts only --rpc, --tx, --pool-file and --evm2"); process::exit(2); }
        }
    }
    let (Some(url), Some(hash)) = (url, hash) else {
        eprintln!("Usage: hl-mev lend-replay --rpc <archive URL> --tx <confirmed transaction hash> [--pool-file pools.json] [--evm2]");
        process::exit(2);
    };
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    match rt.block_on(hl_mev::oev::replay_auction(url, hash, local, catalog.as_deref().unwrap_or_default())) {
        Ok(report) => println!("{report}"),
        Err(e) => { eprintln!("lend-replay: {e}"); process::exit(1); }
    }
}

fn cmd_core_evm_shadow(args: &[String]) {
    let mut rpc = "https://rpc.hyperliquid.xyz/evm".to_string();
    let mut catalog: Option<String> = None;
    let mut ticks = 15usize;
    let mut interval_ms = 1200u64;
    let mut log_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc" => { i += 1; rpc = args[i].clone(); }
            "--catalog" => { i += 1; catalog = Some(args[i].clone()); }
            "--ticks" => { i += 1; ticks = args[i].parse().expect("ticks"); }
            "--interval-ms" => { i += 1; interval_ms = args[i].parse().expect("interval-ms"); }
            "--log" => { i += 1; log_path = Some(args[i].clone()); }
            _ => {}
        }
        i += 1;
    }
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    if let Err(e) = rt.block_on(hl_mev::live::core_evm::run_core_evm_shadow(
        &rpc,
        catalog.as_deref(),
        ticks,
        interval_ms,
        log_path.as_deref(),
    )) {
        eprintln!("core-evm-shadow error: {e}");
        process::exit(1);
    }
}

fn cmd_morpho_liq_live(args: &[String]) {
    let mut cfg = hl_mev::live::morpho_liq::MorphoLiqConfig::default();
    if let Some(v) = arg_val(args, "--rpc") { cfg.rpc = v; }
    if let Some(v) = arg_val(args, "--liquidator") {
        cfg.liquidator = Some(v.parse().expect("valid --liquidator address"));
    }
    if let Some(v) = arg_val(args, "--mode") {
        cfg.mode = match v.as_str() {
            "dry" => hl_mev::live::morpho_liq::LiqMode::Dry,
            "send" => hl_mev::live::morpho_liq::LiqMode::Send,
            other => {
                eprintln!("morpho-liq-live: invalid --mode {other} (expected dry|send)");
                process::exit(2);
            }
        };
    }
    if let Some(v) = arg_val(args, "--data-dir") { cfg.data_dir = v; }
    if let Some(v) = arg_val(args, "--poll-ms") { cfg.poll_ms = v.parse().expect("valid --poll-ms"); }
    if let Some(v) = arg_val(args, "--lookback-blocks") { cfg.lookback_blocks = v.parse().expect("valid --lookback-blocks"); }
    if let Some(v) = arg_val(args, "--max-gas-gwei") { cfg.max_gas_gwei = v.parse().expect("valid --max-gas-gwei"); }
    if let Some(v) = arg_val(args, "--bid-share-bps") { cfg.bid_share_bps = v.parse().expect("valid --bid-share-bps"); }
    if let Some(v) = arg_val(args, "--ticks") { cfg.ticks = v.parse().expect("valid --ticks"); }

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    match rt.block_on(hl_mev::live::morpho_liq::run_morpho_liq_live(&cfg)) {
        Ok(sum) => println!(
            "[morpho-liq] done: ticks={} borrowers={} active={} closest_hf={:?} opps={} sent={} ok={}",
            sum.ticks, sum.total_borrowers, sum.active_borrowers_last_tick, sum.closest_hf, sum.opportunities_seen, sum.txs_sent, sum.txs_succeeded
        ),
        Err(e) => {
            eprintln!("morpho-liq-live error: {e}");
            process::exit(1);
        }
    }
}
