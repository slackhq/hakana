interface Out<T> {}
abstract class Inv<TIn, T> implements Out<T> {}
interface Source<+T> {}
interface Sink<-T> {}

type result_t = shape(
    'status' => string,
    'message' => string,
    'count' => int,
);

type optional_result_t = shape(
    'text' => string,
    ?'display_text' => string,
    ?'sources' => vec<string>,
);

abstract class Res<T> {}

final class OutputRes<T> extends Res<T> {
    public function __construct(public Out<T> $inv, public T $output) {}
}

final class BoundedRes<T as shape(?'display_text' => string, ...)> extends Res<T> {
    public function __construct(public Out<T> $inv, public T $output) {}
}

final class OutputFirst<T> extends Res<T> {
    public function __construct(public T $output, public Out<T> $inv) {}
}

final class NullableOut<T> {
    public function __construct(public ?Out<T> $inv, public T $output) {}
}

final class TwoOuts<T> {
    public function __construct(public Out<T> $first, public Out<T> $second, public T $output) {}
}

final class OutAndVec<T> {
    public function __construct(public Out<T> $inv, public vec<T> $items) {}
}

final class VecAndValue<T> {
    public function __construct(public vec<T> $items, public T $value) {}
}

final class SourceAndValue<T> {
    public function __construct(public Source<T> $source, public T $value) {}
}

final class SinkAndValue<T> {
    public function __construct(public Sink<T> $sink, public T $value) {}
}

final class SourceAndSink<T> {
    public function __construct(public Source<T> $source, public Sink<T> $sink, public T $value) {}
}

abstract class Spec<+T> {}
abstract class Coll<Tk, Tv> {}
final class MapColl<Tk, Tv> extends Coll<Tk, Tv> {}

final class CollSpec<Tk, Tv, T as Coll<Tk, Tv>> extends Spec<T> {
    public function __construct(
        public classname<T> $what,
        public Spec<Tk> $key,
        public Spec<Tv> $value,
    ) {}
}

// T is an invariant type argument of Out<T>, so the first argument fixes it:
// T is result_t. The shape literal has a narrower type, which fits result_t.
function shape_literal(Inv<string, result_t> $inv, int $count): Res<result_t> {
    return new OutputRes($inv, shape('status' => 'ok', 'message' => 'Done', 'count' => $count));
}

function optional_fields(Inv<string, optional_result_t> $inv, string $text): Res<optional_result_t> {
    return new BoundedRes($inv, shape('text' => $text, 'display_text' => $text));
}

function output_first(Inv<string, result_t> $inv): Res<result_t> {
    return new OutputFirst(shape('status' => 'ok', 'message' => 'Done', 'count' => 0), $inv);
}

function wider_scalar(Out<num> $inv): void {
    $res = new OutputRes($inv, 1);
    echo \get_class($res);
}

function nullable_out(Out<num> $inv): void {
    $res = new NullableOut($inv, 1);
    echo \get_class($res);
}

function nullable_out_given_null(): void {
    $res = new NullableOut(null, 1);
    echo \get_class($res);
}

function two_that_agree(Out<num> $first, Out<num> $second): void {
    $res = new TwoOuts($first, $second, 1);
    echo \get_class($res);
}

// The other argument is in a covariant position: a vec<int> fits vec<num>.
function out_and_vec(Out<num> $inv, vec<int> $ints): void {
    $res = new OutAndVec($inv, $ints);
    echo \get_class($res);
}

// No argument fixes T from a covariant or a contravariant position: T can be num.
function covariant_vec(vec<int> $items, num $n): void {
    $res = new VecAndValue($items, $n);
    echo \get_class($res);
}

function covariant_interface(Source<int> $source, num $n): void {
    $res = new SourceAndValue($source, $n);
    echo \get_class($res);
}

function contravariant_interface(Sink<num> $sink, int $n): void {
    $res = new SinkAndValue($sink, $n);
    echo \get_class($res);
}

function source_and_sink(Source<int> $source, Sink<num> $sink): void {
    $res = new SourceAndSink($source, $sink, 1);
    echo \get_class($res);
}

// Tk is not a type argument of classname<T>, so the class name does not fix it.
function class_name<Tk, Tv>(Spec<Tk> $key, Spec<Tv> $value): Spec<MapColl<Tk, Tv>> {
    return new CollSpec(MapColl::class, $key, $value);
}
