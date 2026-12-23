//! An order of the parts of a data-flow graph that is the same on each run.
//!
//! The scan gives a name its number (`StrId`) when the first thread needs it, so the numbers, and
//! with them the order of each hash map, can change from run to run. These keys have the names, and
//! never their numbers.

use super::{
    node::DataFlowNodeId,
    path::{ArrayDataKind, DataFlowPath, MethodReceiver, PathKind, ValueEncoding},
};
use crate::{
    code_location::FilePath,
    functionlike_identifier::FunctionLikeIdentifier,
    method_identifier::MethodIdentifier,
    taint::{SinkType, SourceType},
};
use hakana_str::{Interner, StrId};

/// The names and numbers of a part of the graph, to compare it with another part of its kind.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct Key<'a>(Vec<Piece<'a>>);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Piece<'a> {
    Number(u32),
    Text(&'a str),
}

struct KeyWriter<'a> {
    pieces: Vec<Piece<'a>>,
    interner: &'a Interner,
}

impl<'a> KeyWriter<'a> {
    fn new(interner: &'a Interner) -> Self {
        Self {
            pieces: Vec::with_capacity(8),
            interner,
        }
    }

    fn done(&mut self) -> Key<'a> {
        Key(std::mem::take(&mut self.pieces))
    }

    fn number(&mut self, number: impl Into<u32>) -> &mut Self {
        self.pieces.push(Piece::Number(number.into()));
        self
    }

    fn text(&mut self, text: &'a str) -> &mut Self {
        self.pieces.push(Piece::Text(text));
        self
    }

    fn name(&mut self, name: StrId) -> &mut Self {
        self.pieces.push(Piece::Text(self.interner.lookup(&name)));
        self
    }

    fn names(&mut self, names: &[StrId]) -> &mut Self {
        // The list has the order of the numbers.
        let mut names: Vec<_> = names
            .iter()
            .map(|name| self.interner.lookup(name))
            .collect();
        names.sort_unstable();
        self.number(names.len() as u32);
        self.pieces.extend(names.into_iter().map(Piece::Text));
        self
    }

    fn file(&mut self, file: FilePath) -> &mut Self {
        self.name(file.0)
    }

    fn function(&mut self, function: &FunctionLikeIdentifier) -> &mut Self {
        match function {
            FunctionLikeIdentifier::Function(name) => self.number(0u32).name(*name),
            FunctionLikeIdentifier::Method(class, name) => {
                self.number(1u32).name(*class).name(*name)
            }
            FunctionLikeIdentifier::Closure(file, offset) => {
                self.number(2u32).file(*file).number(*offset)
            }
        }
    }

    fn method(&mut self, method: &MethodIdentifier) -> &mut Self {
        self.name(method.0).name(method.1)
    }

    fn source_type(&mut self, source: &SourceType) -> &mut Self {
        self.number(match source {
            SourceType::UriRequestHeader => 0u32,
            SourceType::NonUriRequestHeader => 1,
            SourceType::RawUserData => 2,
            SourceType::UserData => 3,
            SourceType::UserEmail => 4,
            SourceType::UserPII => 5,
            SourceType::UserPassword => 6,
            SourceType::SystemSecret => 7,
        })
    }

    fn sink_type(&mut self, sink: &'a SinkType) -> &mut Self {
        let number = match sink {
            SinkType::HtmlTag => 0u32,
            SinkType::Sql => 1,
            SinkType::Shell => 2,
            SinkType::FileSystem => 3,
            SinkType::RedirectUri => 4,
            SinkType::Unserialize => 5,
            SinkType::Cookie => 6,
            SinkType::CurlHeader => 7,
            SinkType::CurlUri => 8,
            SinkType::HtmlAttribute => 9,
            SinkType::HtmlAttributeUri => 10,
            SinkType::JavaScript => 11,
            SinkType::Css => 12,
            SinkType::ResponseHeader => 13,
            SinkType::Logging => 14,
            SinkType::Output => 15,
            SinkType::UnauthorizedDataFetchKey => 16,
            SinkType::HtmlActiveResourceUri => 17,
            SinkType::HtmlMediaUri => 18,
            SinkType::Custom(name) => return self.number(19u32).text(name),
        };
        self.number(number)
    }

    fn sink_types(&mut self, sinks: &'a [SinkType]) -> &mut Self {
        self.number(sinks.len() as u32);
        for sink in sinks {
            self.sink_type(sink);
        }
        self
    }

    fn data_kind(&mut self, data: &ArrayDataKind) -> &mut Self {
        self.number(match data {
            ArrayDataKind::ArrayKey => 0u32,
            ArrayDataKind::ArrayValue => 1,
        })
    }

    fn receiver(&mut self, receiver: &MethodReceiver) -> &mut Self {
        self.method(&receiver.callee).names(&receiver.classes);
        match &receiver.caller {
            None => self.number(0u32),
            Some((caller, classes)) => self.number(1u32).method(caller).names(classes),
        }
    }

    fn id(&mut self, id: &'a DataFlowNodeId) -> &mut Self {
        use DataFlowNodeId::*;
        match id {
            String(name) => self.number(0u32).text(name),
            LocalString(name, file, start, end) => {
                (self.number(1u32).text(name).file(*file).number(*start)).number(*end)
            }
            ArrayAssignment(file, start, end) => {
                self.number(2u32).file(*file).number(*start).number(*end)
            }
            ArrayItem(name, file, start, end) => {
                (self.number(3u32).text(name).file(*file).number(*start)).number(*end)
            }
            Return(file, start, end) => self.number(4u32).file(*file).number(*start).number(*end),
            ForInit(start, end) => self.number(5u32).number(*start).number(*end),
            Composition(file, start, end) => {
                self.number(6u32).file(*file).number(*start).number(*end)
            }
            Var(name, file, start, end) => {
                (self.number(7u32).name(name.0).file(*file).number(*start)).number(*end)
            }
            VarNarrowedTo(name, symbol, file, start) => {
                (self.number(8u32).text(name).name(*symbol).file(*file)).number(*start)
            }
            Param(name, file, start, end) => {
                (self.number(9u32).name(name.0).file(*file).number(*start)).number(*end)
            }
            UnlabelledSink(file, start, end) => {
                self.number(10u32).file(*file).number(*start).number(*end)
            }
            ReferenceTo(function) => self.number(11u32).function(function),
            CallTo(function) => self.number(12u32).function(function),
            SpecializedCallTo(function, file, offset) => {
                (self.number(13u32).function(function).file(*file)).number(*offset)
            }
            FunctionLikeArg(function, arg) => self.number(14u32).function(function).number(*arg),
            SpecializedFunctionLikeArg(function, arg, file, offset) => (self
                .number(15u32)
                .function(function)
                .number(*arg)
                .file(*file))
            .number(*offset),
            Property(class, name) => self.number(16u32).name(*class).name(*name),
            SpecializedProperty(class, name, file, start, end) => (self
                .number(17u32)
                .name(*class)
                .name(*name)
                .file(*file)
                .number(*start))
            .number(*end),
            PropertyFetch(variable, name, file, start) => {
                (self.number(18u32).name(variable.0).name(*name).file(*file)).number(*start)
            }
            FunctionLikeOut(function, arg) => self.number(19u32).function(function).number(*arg),
            SpecializedFunctionLikeOut(function, arg, file, offset) => (self
                .number(20u32)
                .function(function)
                .number(*arg)
                .file(*file))
            .number(*offset),
            ThisBeforeMethod(method) => self.number(21u32).method(method),
            SpecializedThisBeforeMethod(method, file, offset) => self
                .number(22u32)
                .method(method)
                .file(*file)
                .number(*offset),
            ThisAfterMethod(method) => self.number(23u32).method(method),
            SpecializedThisAfterMethod(method, file, offset) => self
                .number(24u32)
                .method(method)
                .file(*file)
                .number(*offset),
            Symbol(name) => self.number(25u32).name(*name),
            ShapeFieldAccess(shape, name) => self.number(26u32).name(*shape).text(name),
            InstanceMethodCall(file, start, end) => {
                self.number(27u32).file(*file).number(*start).number(*end)
            }
        }
    }

    fn path(&mut self, path: &'a DataFlowPath) -> &mut Self {
        match &path.kind {
            PathKind::Default => self.number(0u32),
            PathKind::UnknownArrayFetch(data) => self.number(1u32).data_kind(data),
            PathKind::UnknownArrayAssignment(data) => self.number(2u32).data_kind(data),
            PathKind::ArrayFetch(data, key) => self.number(3u32).data_kind(data).text(key),
            PathKind::ArrayAssignment(data, key) => self.number(4u32).data_kind(data).text(key),
            PathKind::PropertyFetch(class, name) => self.number(5u32).name(*class).name(*name),
            PathKind::PropertyAssignment(class, name) => self.number(6u32).name(*class).name(*name),
            PathKind::UnknownPropertyFetch => self.number(7u32),
            PathKind::UnknownPropertyAssignment => self.number(8u32),
            PathKind::Serialize => self.number(9u32),
            PathKind::RemoveDictKey(key) => self.number(10u32).text(key),
            PathKind::RefineSymbol(name) => self.number(11u32).name(*name),
            PathKind::ScalarTypeGuard => self.number(12u32),
            PathKind::Aggregate => self.number(13u32),
            PathKind::Superglobal(name) => self.number(14u32).text(name),
            PathKind::Encode(ValueEncoding::HtmlSafeJson) => self.number(15u32),
            PathKind::StringComposition => self.number(16u32),
            PathKind::UriSuffix(prefix) => {
                // The list has the order of the numbers.
                let functions = prefix.dependencies.iter();
                let mut functions: Vec<_> = functions
                    .map(|function| KeyWriter::new(self.interner).function(function).done())
                    .collect();
                functions.sort_unstable();
                self.number(17u32).number(functions.len() as u32);
                self.pieces
                    .extend(functions.into_iter().flat_map(|key| key.0));
                &mut *self
            }
            PathKind::AcceptHtmlSafeJson => self.number(18u32),
            PathKind::StringTransform => self.number(19u32),
            PathKind::MethodReturn(receiver) => self.number(20u32).receiver(receiver),
            PathKind::ResourceContent => self.number(21u32),
            PathKind::ReadResource => self.number(22u32),
        };
        self.sink_types(&path.added_taints)
            .sink_types(&path.removed_taints)
            .number(path.source_transforms.len() as u32);
        for (from, to) in &path.source_transforms {
            self.source_type(from).source_type(to);
        }
        self
    }
}

pub fn id_key<'a>(id: &'a DataFlowNodeId, interner: &'a Interner) -> Key<'a> {
    KeyWriter::new(interner).id(id).done()
}

/// Two paths between the same nodes have one key only if they are equal.
pub fn path_key<'a>(path: &'a DataFlowPath, interner: &'a Interner) -> Key<'a> {
    KeyWriter::new(interner).path(path).done()
}

/// A call is a file and an offset in it.
pub fn call_key((file, offset): (FilePath, u32), interner: &Interner) -> (&str, u32) {
    (interner.lookup(&file.0), offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VarId;

    /// Each id and each path, with the names in two orders: the order of the results is the same.
    #[test]
    fn the_order_does_not_depend_on_the_numbers_of_the_names() {
        let orders = [["a", "b", "c", "d"], ["d", "c", "b", "a"]].map(|names| {
            let mut interner = Interner::default();
            for name in names {
                interner.intern(name.to_string());
            }
            let name = |text: &str| interner.get(text).unwrap();
            let file = FilePath(name("a"));
            let mut ids = vec![];
            for text in ["d", "b", "c"] {
                let name = name(text);
                let method = MethodIdentifier(name, name);
                ids.extend([
                    DataFlowNodeId::String(text.into()),
                    DataFlowNodeId::Var(VarId(name), file, 0, 1),
                    DataFlowNodeId::Property(name, file.0),
                    DataFlowNodeId::CallTo(FunctionLikeIdentifier::Function(name)),
                    DataFlowNodeId::CallTo(FunctionLikeIdentifier::Closure(FilePath(name), 3)),
                    DataFlowNodeId::SpecializedThisAfterMethod(method, FilePath(name), 5),
                ]);
            }
            let mut ids: Vec<_> = ids.iter().collect();
            ids.sort_by_cached_key(|id| id_key(id, &interner));
            let ids: Vec<_> = ids
                .iter()
                .map(|id| id.to_trace_label(&interner, "project"))
                .collect();

            let paths: Vec<_> = ["c", "d", "b"]
                .into_iter()
                .flat_map(|text| {
                    let mut classes = vec![name(text), file.0];
                    classes.sort();
                    let receiver = MethodReceiver {
                        callee: MethodIdentifier(file.0, file.0),
                        caller: None,
                        classes,
                    };
                    [
                        PathKind::PropertyFetch(file.0, name(text)),
                        PathKind::MethodReturn(std::sync::Arc::new(receiver)),
                        PathKind::RefineSymbol(name(text)),
                    ]
                })
                .map(|kind| DataFlowPath {
                    kind,
                    added_taints: vec![],
                    removed_taints: vec![],
                    source_transforms: vec![],
                })
                .collect();
            let mut paths: Vec<_> = paths.iter().collect();
            paths.sort_by_cached_key(|path| path_key(path, &interner));
            let paths: Vec<_> = paths
                .iter()
                .map(|path| match &path.kind {
                    PathKind::PropertyFetch(_, name) | PathKind::RefineSymbol(name) => {
                        interner.lookup(name).to_string()
                    }
                    PathKind::MethodReturn(receiver) => {
                        let classes = receiver.classes.iter();
                        let mut classes: Vec<_> =
                            classes.map(|class| interner.lookup(class)).collect();
                        classes.sort_unstable();
                        classes.concat()
                    }
                    _ => unreachable!(),
                })
                .collect();
            (ids, paths)
        });
        assert_eq!(orders[0], orders[1]);
        assert_eq!(
            orders[0].1,
            ["b", "c", "d", "b", "c", "d", "ab", "ac", "ad"]
        );
    }
}
