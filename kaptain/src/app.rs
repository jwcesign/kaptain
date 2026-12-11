// Copyright 2026 The Kaptain Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Controller bootstrap and process shutdown.

use std::error::Error;
use std::io::IsTerminal;
use std::path::PathBuf;

use tracing_subscriber::EnvFilter;

use kaptain::{AwsProvider, CloudProvider, Config};

use crate::defaults::DEFAULT_LOG_LEVEL;
use crate::version::COMMIT;

pub(crate) async fn run(config_path: PathBuf) -> Result<(), Box<dyn Error>> {
    init_logging();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        commit = COMMIT,
        "Starting Kaptain"
    );
    let config = Config::load(config_path)?;
    let _kubernetes = kube::Client::try_default().await?;

    match config.cloud_provider {
        CloudProvider::Aws => {
            let _aws = AwsProvider::load().await?;
            tracing::info!(
                cloud_provider = "aws",
                "AWS and Kubernetes clients initialized"
            );
            shutdown_signal().await?;
        }
    }
    Ok(())
}

fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(DEFAULT_LOG_LEVEL.into())
                .from_env_lossy(),
        )
        .with_ansi(std::io::stdout().is_terminal())
        .with_writer(std::io::stdout)
        .init();
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
