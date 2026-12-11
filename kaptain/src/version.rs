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

//! Version strings derived from build-time Git metadata.

mod build {
    include!(concat!(env!("OUT_DIR"), "/shadow.rs"));
}

pub(crate) const COMMIT: &str = if build::SHORT_COMMIT.is_empty() {
    "unknown"
} else if build::GIT_CLEAN {
    build::SHORT_COMMIT
} else {
    const_format::concatcp!(build::SHORT_COMMIT, "-dirty")
};

pub(crate) const VERSION: &str =
    const_format::concatcp!(env!("CARGO_PKG_VERSION"), " (", COMMIT, ")");
