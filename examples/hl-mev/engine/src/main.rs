//! hl-mev CLI: backtest, dst, shadow, hip-shadow, pack subcommands.

use std::env;
use std::fs;
use std::process;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: hl-mev <backtest|dst|shadow|hip-shadow|pack|wallet|deploy-executor|live|hl-eth-dst|hl-eth-shadow|hl-eth-live> [options]");
        process::exit(1);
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
        "live" => cmd_live(&args[2..]),
        "hl-eth-shadow" => cmd_hl_eth_shadow(&args[2..]),
        "hl-eth-live" => cmd_hl_eth_live(&args[2..]),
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
    let mut rpc = "https://rpc.hyperliquid.xyz/evm".to_string();
    let mut blocks = 5usize;
    let mut params_path = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc" => { i += 1; if i < args.len() { rpc = args[i].clone(); } }
            "--blocks" => { i += 1; if i < args.len() { blocks = args[i].parse().unwrap_or(5); } }
            "--params" => { i += 1; if i < args.len() { params_path = args[i].clone(); } }
            _ => {}
        }
        i += 1;
    }
    let params = if params_path.is_empty() {
        hl_mev::strategy::StrategyParams::default()
    } else {
        serde_json::from_str(&fs::read_to_string(&params_path).expect("read params")).expect("parse params")
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let reports = rt.block_on(hl_mev::live::run_hip_shadow(&rpc, blocks, &params));
    println!("hip-shadow: {} reports", reports.len());
    for r in &reports {
        println!(
            "  block={} hip3_dexs={} hip3_markets={} hip4_outcomes={} hip2_grids={} opps={} latency={}us",
            r.block_number, r.hip3_dex_count, r.hip3_market_count,
            r.hip4_outcome_count, r.hip2_grid_count, r.opportunities_found, r.plan_latency_us
        );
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
    let send = args.iter().any(|a| a == "--send");
    let key = arg_val(args, "--key-hex").or_else(|| env::var("MEV_PRIVATE_KEY").ok());
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    if let Err(e) = rt.block_on(hl_mev::live::executor::deploy_executor(&rpc, key.as_deref(), send)) {
        eprintln!("deploy-executor error: {e}"); process::exit(1);
    }
}

fn cmd_live(args: &[String]) {
    let cfg = hl_mev::live::executor::LiveConfig {
        rpc: arg_val(args, "--rpc").unwrap_or_else(|| "https://rpc.hyperliquid.xyz/evm".to_string()),
        executor: arg_val(args, "--executor").and_then(|s| s.parse().ok()),
        key_hex: arg_val(args, "--key-hex").or_else(|| env::var("MEV_PRIVATE_KEY").ok()),
        data_dir: arg_val(args, "--data-dir").unwrap_or_else(|| "/tmp/hl_live".to_string()),
        lookback_blocks: arg_val(args, "--lookback").and_then(|s| s.parse().ok()).unwrap_or(35),
        max_blocks: arg_val(args, "--blocks").and_then(|s| s.parse().ok()).unwrap_or(10),
        max_pools: arg_val(args, "--max-pools").and_then(|s| s.parse().ok()).unwrap_or(48),
        send: args.iter().any(|a| a == "--send"),
        max_daily_loss_hype: arg_val(args, "--max-daily-loss-hype").and_then(|s| s.parse().ok()).unwrap_or(0.5),
        max_priority_gwei: arg_val(args, "--max-priority-gwei").and_then(|s| s.parse().ok()).unwrap_or(50.0),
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
        eth_rpc: arg_val(args, "--eth-rpc").unwrap_or_else(|| "http://100.98.161.1:8545".to_string()),
        hl_key_hex: arg_val(args, "--key-hex").or_else(|| env::var("HL_PRIVATE_KEY").or_else(|_| env::var("MEV_PRIVATE_KEY")).ok()),
        data_dir: arg_val(args, "--data-dir").unwrap_or_else(|| "/tmp/hl_eth_live".to_string()),
        ticks: arg_val(args, "--ticks").and_then(|s| s.parse().ok()).unwrap_or(5),
        poll_ms: arg_val(args, "--poll-ms").and_then(|s| s.parse().ok()).unwrap_or(1000),
        send: args.iter().any(|a| a == "--send"),
        leg_order: hl_mev::cross_chain::coordinator::LegOrder::EthFirst,
        max_notional_usd: arg_val(args, "--max-notional-usd").and_then(|s| s.parse().ok()).unwrap_or(5_000.0),
        max_net_delta_usd: arg_val(args, "--max-delta-usd").and_then(|s| s.parse().ok()).unwrap_or(10_000.0),
        max_daily_loss_usd: arg_val(args, "--max-daily-loss-usd").and_then(|s| s.parse().ok()).unwrap_or(250.0),
        min_net_profit_usd: arg_val(args, "--min-profit-usd").and_then(|s| s.parse().ok()).unwrap_or(2.0),
    };
    let _ = fs::create_dir_all(&cfg.data_dir);
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    match rt.block_on(hl_mev::cross_chain::coordinator::run_hl_eth_live(&cfg)) {
        Ok(sum) => println!("[hl-eth-live] done: ticks={} opps={} hl_orders={} best_net=${:.2}",
            sum.ticks, sum.opportunities, sum.hl_orders_sent, sum.best_net_profit_usd),
        Err(e) => { eprintln!("hl-eth-live error: {e}"); process::exit(1); }
    }
}
