interface Out<T> {}
abstract class Inv<TIn, T> implements Out<T> {}

type result_t = shape(
    'status' => string,
    'count' => int,
);

final class OutputRes<T> {
    public function __construct(public Out<T> $inv, public T $output) {}
}

final class OutputFirst<T> {
    public function __construct(public T $output, public Out<T> $inv) {}
}

// The first argument fixes T: it is result_t. The second argument does not fit it.
function wrong_field_type(Inv<string, result_t> $inv): void {
    $res = new OutputRes($inv, shape('status' => 'ok', 'count' => 'three'));
    echo \get_class($res);
}

function wrong_scalar(Out<int> $inv): void {
    $res = new OutputRes($inv, 'three');
    echo \get_class($res);
}

function wrong_output_first(Out<int> $inv): void {
    $res = new OutputFirst('three', $inv);
    echo \get_class($res);
}

final class TwoOuts<T> {
    public function __construct(public Out<T> $first, public Out<T> $second, public T $output) {}
}

// Two arguments fix T, and they do not agree: one of them is reported.
function two_that_disagree(Out<int> $ints, Out<num> $nums): void {
    $res = new TwoOuts($ints, $nums, 1);
    echo \get_class($res);
}

function two_that_disagree_other_order(Out<int> $ints, Out<num> $nums): void {
    $res = new TwoOuts($nums, $ints, 1);
    echo \get_class($res);
}
