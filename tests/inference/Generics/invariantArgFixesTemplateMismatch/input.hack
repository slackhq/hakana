interface Out<T> { public function get(): T; }
interface Sink<-T> {}
interface Source<+T> {}
final class A<T> { public function __construct(public Out<T> $o, public T $v) {} public function set(T $v): void {} }
final class NullArg<T> { public function __construct(public Out<?T> $o, public T $v) {} }
final class VecArg<T> { public function __construct(public Out<vec<T>> $o, public T $v) {} }
final class VecOut<T> { public function __construct(public vec<Out<T>> $o, public T $v) {} }
final class Deep<T> { public function __construct(public Out<Out<T>> $o, public T $v) {} }
final class InSink<T> { public function __construct(public Sink<Out<T>> $o, public T $v) {} }
final class OutSink<T> { public function __construct(public Out<Sink<T>> $o, public T $v) {} }
final class OutFn<T> { public function __construct(public Out<(function(T): void)> $o, public T $v) {} }
final class Name<T> { public function __construct(public Out<T> $o, public classname<T> $c) {} }
final class NameFirst<T> { public function __construct(public classname<T> $c, public Out<T> $o) {} }
final class Vari<T> { public function __construct(public Out<T> $o, T ...$v) {} }
final class Bound<Tk, T as Out<Tk>> { public function __construct(public T $o, public Tk $v) {} }
final class Two<T> { public function __construct(public Out<T> $a, public Out<T> $b) {} }
function f<T>(Out<T> $o, T $v): T { return $v; }
function fnull<T>(Out<?T> $o, T $v): T { return $v; }
function fvec<T>(Out<vec<T>> $o, T $v): T { return $v; }
function ffn<T>(Out<(function(T): void)> $o, T $v): T { return $v; }
function fname<T>(Out<T> $o, classname<T> $v): T { throw new \Exception(''); }
function ftwo<T>(Out<T> $a, Out<T> $b): T { return $a->get(); }
function fcb<T>((function(Out<T>): void) $f, T $v): T { return $v; }
final class Two2<T> { public function __construct(public Out<?T> $a, public Out<?T> $b) {} }
abstract class P {}
final class C extends P {}

// Each issue is on the argument that does not fit the type that is fixed.
function nullable(Out<?num> $o): void {
    \var_dump(new NullArg($o, 'x'));
}

function nested_vec(Out<vec<num>> $o): void {
    \var_dump(new VecArg($o, 'x'));
}

function vec_of_out(vec<Out<num>> $o): void {
    \var_dump(new VecOut($o, 'x'));
}

function nested_out(Out<Out<num>> $o): void {
    \var_dump(new Deep($o, 'x'));
}

function invariant_in_contravariant(Sink<Out<num>> $o): void {
    \var_dump(new InSink($o, 'x'));
}

function contravariant_in_invariant(Out<Sink<num>> $o): void {
    \var_dump(new OutSink($o, 'x'));
}

function function_type_param(Out<(function(num): void)> $o): void {
    \var_dump(new OutFn($o, 'x'));
}

function class_name(Out<C> $o): void {
    \var_dump(new Name($o, P::class));
}

function class_name_first(Out<C> $o): void {
    \var_dump(new NameFirst(P::class, $o));
}

function unpacked(Out<num> $o, vec<string> $v): void {
    \var_dump(new Vari($o, ...$v));
}

function through_the_bound_of_a_param(Out<num> $o): void {
    \var_dump(new Bound($o, 'x'));
}

function two_that_disagree(Out<num> $a, Out<int> $b): void {
    \var_dump(new Two($a, $b));
    \var_dump(new Two($b, $a));
}

function later_write(Out<num> $o): void {
    $a = new A($o, 1);
    $a->set('x');
}

function two_nullable_that_disagree(Out<?num> $a, Out<?int> $b): void {
    \var_dump(new Two2($a, $b));
    \var_dump(new Two2($b, $a));
}

function calls(
    Out<num> $o,
    Out<?num> $n,
    Out<vec<num>> $v,
    Out<(function(num): void)> $c,
    Out<C> $p,
    Out<int> $i,
): void {
    \var_dump(f($o, 'x'));
    \var_dump(fnull($n, 'x'));
    \var_dump(fvec($v, 'x'));
    \var_dump(ffn($c, 'x'));
    \var_dump(fname($p, P::class));
    \var_dump(ftwo($o, $i));
    \var_dump(fcb((Out<num> $x) ==> {}, 'x'));
    // The result is a num, though the value is an int.
    takes_int(f($o, 1));
}
function takes_int(int $i): void {}
