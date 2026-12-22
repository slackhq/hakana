interface Out<T> {}
abstract class StringOut implements Out<string> {}
abstract class IntOut implements Out<int> {}

final class A<T> {
    public function __construct(public Out<T> $o, public T $v) {}
    public function set(T $v): void {
        $this->v = $v;
    }
}

function same_call(Out<vec<int>> $o, vec $v): void {
    \var_dump(new A($o, $v));
}

function later_write(Out<vec<int>> $o, vec $v): void {
    $a = new A($o, vec[1]);
    $a->set($v);
}

function later_shape(Out<shape('a' => int)> $o, $v): void {
    $a = new A($o, shape('a' => 1));
    $a->set(shape('a' => $v));
}

// A dict never fits a vec, whatever its type arguments are.
function not_because_of_any(Out<vec<int>> $o, dict $v): void {
    $a = new A($o, vec[1]);
    $a->set($v);
}
