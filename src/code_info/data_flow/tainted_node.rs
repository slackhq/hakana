use super::{
    node::{DataFlowNode, DataFlowNodeId, DataFlowNodeKind},
    path::PathKind,
};

use core::panic;
use std::{collections::BTreeSet, sync::Arc};

use hakana_str::Interner;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    code_location::{FilePath, HPos},
    taint::{self, SinkType, SourceType},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintedNode {
    pub id: DataFlowNodeId,
    pub pos: Option<Arc<HPos>>,
    pub is_specialized: bool,
    pub taint_sources: Vec<SourceType>,
    pub taint_sinks: Vec<SinkType>,
    pub previous: Option<Arc<TaintedNode>>,
    pub path_types: Vec<PathKind>,
    pub specialized_calls: FxHashMap<(FilePath, u32), FxHashSet<DataFlowNodeId>>,
    /// The `security_analysis.ignore_sink_files` pairs whose files this path has passed, one
    /// bit each, as the security search sets them; `None` when there are none. Part of the
    /// visit key: a path that passed such a file and one that did not must not merge.
    #[serde(default)]
    pub ignored_sink_pairs: Option<Arc<Vec<u64>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JavaScriptValueState {
    Unknown,
    JsonExpression,
    ComposedJson,
}

impl TaintedNode {
    pub fn has_unread_resource_content(&self) -> bool {
        self.path_types
            .iter()
            .rev()
            .find_map(|path| match path {
                PathKind::ResourceContent => Some(true),
                PathKind::ReadResource => Some(false),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Encoding belongs to a particular route through the graph. An encoded
    /// alternative cannot sanitize an unencoded alternative at the same node.
    fn javascript_value_state(&self) -> JavaScriptValueState {
        use JavaScriptValueState::*;
        let mut state = Unknown;
        for step in &self.path_types {
            match step {
                PathKind::Encode(super::path::ValueEncoding::HtmlSafeJson) => {
                    state = JsonExpression
                }
                PathKind::StringComposition | PathKind::UriSuffix(_) => {
                    if state != Unknown {
                        state = ComposedJson;
                    }
                }
                PathKind::StringTransform
                | PathKind::Serialize
                | PathKind::ArrayFetch(..)
                | PathKind::UnknownArrayFetch(..)
                | PathKind::PropertyFetch(..)
                | PathKind::UnknownPropertyFetch => state = Unknown,
                _ => {}
            }
        }
        state
    }

    pub fn has_html_safe_javascript(&self, accepts_composed_json: bool) -> bool {
        match self.javascript_value_state() {
            JavaScriptValueState::JsonExpression => true,
            JavaScriptValueState::ComposedJson => accepts_composed_json,
            JavaScriptValueState::Unknown => false,
        }
    }

    pub fn get_trace(&self, interner: &Interner, root_dir: &str) -> String {
        let mut source_descriptor = format!(
            "{}{}",
            self.id.to_trace_label(interner, root_dir),
            if let Some(pos) = &self.pos {
                format!(
                    " ({}:{}:{})",
                    &pos.file_path.get_relative_path(interner, root_dir),
                    pos.start_line,
                    pos.start_column
                )
            } else {
                "".to_string()
            }
        );

        if let Some(previous_source) = &self.previous {
            let path = self.path_types.iter().last();
            source_descriptor = format!(
                "{} {} {}",
                previous_source.get_trace(interner, root_dir),
                if let Some(path) = path {
                    format!("--{}-->", path)
                } else {
                    "-->".to_string()
                },
                source_descriptor
            );
        }

        source_descriptor
    }

    pub fn get_taint_sources(&self) -> &Vec<SourceType> {
        if !self.taint_sources.is_empty() {
            return &self.taint_sources;
        }

        if let Some(previous_source) = &self.previous {
            return previous_source.get_taint_sources();
        }

        &self.taint_sources
    }

    pub fn from(node: &DataFlowNode) -> Self {
        match &node.kind {
            DataFlowNodeKind::Vertex {
                pos,
                is_specialized,
                ..
            } => TaintedNode {
                id: node.id.clone(),
                pos: pos.as_ref().map(|p| Arc::new(*p)),
                is_specialized: *is_specialized,
                taint_sinks: vec![],
                previous: None,
                path_types: Vec::new(),
                specialized_calls: FxHashMap::default(),
                ignored_sink_pairs: None,
                taint_sources: vec![],
            },
            DataFlowNodeKind::TaintSource { pos, types, .. } => {
                let mut sinks = vec![];

                for source_type in types {
                    sinks.extend(taint::get_sinks_for_sources(source_type));
                }

                TaintedNode {
                    id: node.id.clone(),
                    pos: pos.as_ref().map(|p| Arc::new(*p)),
                    is_specialized: false,
                    taint_sinks: sinks,
                    previous: None,
                    path_types: Vec::new(),
                    specialized_calls: FxHashMap::default(),
                    ignored_sink_pairs: None,
                    taint_sources: types.clone(),
                }
            }
            DataFlowNodeKind::TaintSink { pos, types, .. } => TaintedNode {
                id: node.id.clone(),
                pos: Some(Arc::new(*pos)),
                // A parameter can be both a sink and an input to its function
                // body. Preserve the call context when following that input.
                is_specialized: matches!(node.id, DataFlowNodeId::SpecializedFunctionLikeArg(..)),
                taint_sinks: types.clone(),
                taint_sources: vec![],
                previous: None,
                path_types: Vec::new(),
                specialized_calls: FxHashMap::default(),
                ignored_sink_pairs: None,
            },
            DataFlowNodeKind::DataSource { pos, target_id, .. } => TaintedNode {
                id: node.id.clone(),
                pos: Some(Arc::new(*pos)),
                is_specialized: false,
                taint_sinks: vec![SinkType::Custom(target_id.clone())],
                previous: None,
                path_types: Vec::new(),
                specialized_calls: FxHashMap::default(),
                ignored_sink_pairs: None,
                taint_sources: vec![],
            },
            _ => {
                panic!("Unrecognised node kind {:#?}", node.kind);
            }
        }
    }

    pub fn get_unique_source_id(&self, interner: &Interner) -> String {
        let mut id = self.id.to_string(interner)
            + "|"
            + self
                .path_types
                .iter()
                .filter(|t| {
                    !matches!(
                        t,
                        PathKind::Default
                            | PathKind::MethodReturn(_)
                            | PathKind::StringTransform
                            | PathKind::StringComposition
                            | PathKind::UriSuffix(_)
                            | PathKind::AcceptHtmlSafeJson
                    )
                })
                .map(|k| k.to_unique_string())
                .collect::<Vec<_>>()
                .join("-")
                .as_str()
            + "|";

        for taint_type in self
            .taint_sinks
            .iter()
            .map(|t| t.to_string())
            .collect::<BTreeSet<_>>()
        {
            id += "-";
            id += taint_type.as_str();
        }

        id += "|";

        for source in self
            .get_taint_sources()
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>()
        {
            id += &source;
            id += ",";
        }
        id += "|";

        for specialization in self
            .specialized_calls
            .iter()
            .map(|t| format!("{}:{}", t.0.0.0.0, t.0.1))
            .collect::<BTreeSet<_>>()
        {
            id += "-";
            id += &specialization;
        }

        id.push_str(match self.javascript_value_state() {
            JavaScriptValueState::Unknown => "|js:unknown",
            JavaScriptValueState::JsonExpression => "|js:json",
            JavaScriptValueState::ComposedJson => "|js:composed-json",
        });
        if let Some(bindings) = super::path::method_receiver_bindings(self.path_types.iter())
            && !bindings.is_empty()
        {
            id.push_str(&format!("|receivers:{bindings:?}"));
        }
        if let Some(bits) = &self.ignored_sink_pairs {
            id.push_str("|ignored:");
            id.push_str(
                &bits
                    .iter()
                    .map(|word| format!("{word:x}"))
                    .collect::<Vec<_>>()
                    .join("."),
            );
        }
        id
    }
}
