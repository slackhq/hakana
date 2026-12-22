interface Out<T> { public function get(): T; }
abstract class IntOut implements Out<num> {}
interface Sink<-T> {}
interface Source<+T> {}
final class Box<T> { public function __construct(private T $v) {} public function set(T $v): void { $this->v = $v; } public function get(): T { return $this->v; } }
final class A<T> { public function __construct(public Out<T> $o, public T $v) {} public function set(T $v): void {} }
final class NullArg<T> { public function __construct(public Out<?T> $o, public T $v) {} }
final class VecArg<T> { public function __construct(public Out<vec<T>> $o, public T $v) {} }
final class VecOut<T> { public function __construct(public vec<Out<T>> $o, public T $v) {} }
final class Deep<T> { public function __construct(public Out<Out<T>> $o, public T $v) {} }
final class InSink<T> { public function __construct(public Sink<Out<T>> $o, public T $v) {} }
final class OutSink<T> { public function __construct(public Out<Sink<T>> $o, public T $v) {} }
final class OutFn<T> { public function __construct(public Out<(function(T): void)> $o, public T $v) {} }
final class SinkOut<T> { public function __construct(public Sink<T> $s, public Out<T> $o, public T $v) {} }
final class BoxArg<T> { public function __construct(public Box<T> $o, public T $v) {} }
final class Name<T> { public function __construct(public Out<T> $o, public classname<T> $c) {} }
final class NameFirst<T> { public function __construct(public classname<T> $c, public Out<T> $o) {} }
final class Vari<T> { public function __construct(public Out<T> $o, T ...$v) {} }
final class Bound<Tk, T as Out<Tk>> { public function __construct(public T $o, public Tk $v) {} }
function f<T>(Out<T> $o, T $v): T { return $v; }
function fnull<T>(Out<?T> $o, T $v): T { return $v; }
function fvec<T>(Out<vec<T>> $o, T $v): T { return $v; }
function ffn<T>(Out<(function(T): void)> $o, T $v): T { return $v; }
function fname<T>(Out<T> $o, classname<T> $v): T { throw new \Exception(''); }
function fcb<T>((function(Out<T>): void) $f, T $v): T { return $v; }
function fsink<T>(Sink<T> $s, Out<T> $o): T { return $o->get(); }
final class Two2<T> { public function __construct(public Out<?T> $a, public Out<?T> $b) {} }
abstract class P {}
final class C extends P {}

// An invariant type argument fixes T, however deep it is. The other arguments
// only have to fit that type.
function nullable(Out<?num> $o): void {
    \var_dump(new NullArg($o, 1));
}

function nullable_given_null(Out<?int> $o): void {
    \var_dump(new NullArg($o, null));
}

function nested_vec(Out<vec<num>> $o): void {
    \var_dump(new VecArg($o, 1));
}

function vec_of_out(vec<Out<num>> $o): void {
    \var_dump(new VecOut($o, 1));
}

function nested_out(Out<Out<num>> $o): void {
    \var_dump(new Deep($o, 1));
}

function invariant_in_contravariant(Sink<Out<num>> $o): void {
    \var_dump(new InSink($o, 1));
}

function contravariant_in_invariant(Out<Sink<num>> $o): void {
    \var_dump(new OutSink($o, 1));
}

function function_type_param(Out<(function(num): void)> $o): void {
    \var_dump(new OutFn($o, 1));
}

function contravariant_is_only_a_guess(Sink<num> $s, Out<int> $o): void {
    $x = new SinkOut($s, $o, 1);
    \var_dump($x);
}

function open_type_gets_wider(): void {
    $b = new Box(1);
    \var_dump(new BoxArg($b, 'x'));
}

function class_name(Out<P> $o): void {
    \var_dump(new Name($o, C::class));
}

function class_name_first(Out<P> $o): void {
    \var_dump(new NameFirst(C::class, $o));
}

function unpacked_and_variadic(Out<num> $o, vec<int> $v): void {
    \var_dump(new Vari($o, ...$v));
    \var_dump(new Vari($o, 1, 1.5));
}

function through_the_bound_of_a_param(Out<num> $o): void {
    \var_dump(new Bound($o, 1));
}

function inherited_type_argument(IntOut $o): void {
    \var_dump(new A($o, 1));
}

function later_write(Out<num> $o): A<num> {
    $a = new A($o, 1);
    $a->set(1.5);
    return $a;
}

function type_param_of_the_caller<T as num>(Out<T> $o, T $v): A<T> {
    return new A($o, $v);
}

function mixed_type(Out<mixed> $o): A<mixed> {
    return new A($o, 1);
}

function nullable_not_given_null(Out<?int> $o): void {
    $n = new NullArg($o, 1);
    \var_dump($n);
}

function two_that_agree(Out<?int> $a, Out<?int> $b, Out<num> $c): void {
    \var_dump(new Two2($a, $b));
    $x = new A($c, 1);
    $x->set(1.5);
    \var_dump($x);
}

function explicit_type_argument(Out<num> $o): void {
    \var_dump(new A<num>($o, 1));
}

// The type of a function call's result is the fixed type too.
function calls(
    Out<num> $o,
    Out<?num> $n,
    Out<vec<num>> $v,
    Out<(function(num): void)> $c,
    Out<P> $p,
    Sink<num> $s,
    Out<int> $i,
): void {
    takes_num(f($o, 1));
    takes_num(fnull($n, 1));
    takes_num(fvec($v, 1));
    takes_num(ffn($c, 1));
    takes_p(fname($p, C::class));
    takes_num(fsink($s, $i));
    takes_num(fcb((Out<num> $x) ==> {}, 1));
}
function takes_num(num $n): void {}
function takes_p(P $p): void {}

final class MyRef<T> {
    public function __construct(private T $value) {}
    public function get(): T {
        return $this->value;
    }
    public function set(T $value): void {
        $this->value = $value;
    }
}

// The empty Vector has no type of its own that has to fit Vector<int>.
function untyped_value(?int $i): MyRef<Vector<int>> {
    $ref = new MyRef(Vector {});
    if ($i !== null) {
        $values = $ref->get();
        $values[] = $i;
        $ref->set($values);
    }
    return $ref;
}
