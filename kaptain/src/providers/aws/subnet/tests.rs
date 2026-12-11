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

use super::*;

fn selector(id: Option<&str>, tags: &[(&str, &str)]) -> SubnetSelectorTerm {
    SubnetSelectorTerm {
        id: id.map(str::to_owned),
        tags: tags
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
    }
}

#[test]
fn filters_combine_id_tags_and_existence_without_losing_constraints() {
    let term = selector(
        Some("subnet-aaaa"),
        &[
            ("Name", "private-*"),
            ("empty", ""),
            ("owner", "*"),
            ("purpose", "batch"),
        ],
    );
    let filters = filters(&term).unwrap();
    let actual: Vec<_> = filters
        .iter()
        .map(|filter| {
            (
                filter.name().unwrap(),
                filter
                    .values()
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("subnet-id", vec!["subnet-aaaa"]),
            ("tag:Name", vec!["private-*"]),
            ("tag:empty", vec![""]),
            ("tag-key", vec!["owner"]),
            ("tag:purpose", vec!["batch"]),
        ]
    );
}
