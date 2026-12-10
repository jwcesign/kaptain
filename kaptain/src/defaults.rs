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

//! Default configuration values for the controller executable.

use tracing_subscriber::filter::LevelFilter;

/// Default path to the mounted controller configuration file.
pub(crate) const DEFAULT_CONFIG_PATH: &str = "/etc/kaptain/config.yaml";

/// Fallback log level when RUST_LOG has no valid directives.
pub(crate) const DEFAULT_LOG_LEVEL: LevelFilter = LevelFilter::INFO;
