use anyhow::Result;
use blocknexus_agent::agent::Agent;
use blocknexus_agent::config::{self, PROTOCOL_VERSION};
use blocknexus_agent::{system, transport};
use std::sync::Arc;

fn print_help() {
    println!("BlockNexus Rust Agent");
    println!("用法:");
    println!("  blocknexus-agent --listen <端口> --token <token> --id <serverId> [--tls-cert <pem> --tls-key <pem>]");
    println!("  blocknexus-agent --panel <ws://或wss://地址> --token <token> --id <serverId>");
    println!("  blocknexus-agent --version");
    println!("其他参数: --dir <目录> --instances <目录> --insecure --config <agent.json>");
    println!("CLI 未给出时也会读取 agent.json（默认在 exe 同目录）与 BLOCKNEXUS_* 环境变量。");
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{PROTOCOL_VERSION}");
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }

    transport::install_crypto_provider();
    let cfg = config::load()?;
    system::prime_cpu();
    println!("{PROTOCOL_VERSION}");
    println!("实例目录: {}", cfg.instances.display());
    if let Some(port) = cfg.listen {
        println!(
            "运行模式: 监听端口 {port}{}（等待面板连入）",
            if cfg.tls.is_some() { "（TLS）" } else { "" }
        );
    } else if let Some(panel) = &cfg.panel {
        println!("运行模式: 主动连接面板 {panel}");
    }
    let agent = Arc::new(Agent::new(cfg)?);
    let run = agent.clone().run();
    tokio::pin!(run);
    let shutdown_signal = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut term) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    tokio::select! {
        result = &mut run => result,
        _ = shutdown_signal => {
            println!("收到退出信号，正在停止运行中的实例…");
            agent.manager.shutdown().await;
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("✗ {e:#}");
        std::process::exit(1);
    }
}
