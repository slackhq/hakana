// A type parameter is compared with a generic type through its bound, and a
// call's own type parameters are solved from that bound, as hh does.
interface Rel<T> {}
abstract class Model<TA, TSelf> {}

function e1<TA, TR as Model<TA, TR>>(Rel<TR> $models): void {}
function e2<TA, TR as Model<TA, TR>>(Rel<TR> $models): void { e1($models); }
function e3<TR as Model<int, TR>>(Rel<TR> $models): void { e1($models); }
final class U extends Model<int, U> {}
function e4(Rel<U> $r): void { e1($r); }
function e5(Rel<int> $r): void { e1($r); }
function f1<TR as Model<int, TR>>(TR $m): void {}
function f2<TR as Model<string, TR>>(TR $m): void { f1($m); }
function g1(Model<int, U> $m): void {}
function g2<TR as Model<string, U>>(TR $m): void { g1($m); }
function g3<TR as Model<int, U>>(TR $m): void { g1($m); }
final class C<TC as Model<int, TC>> {
  public function m(Rel<TC> $r): void { e1($r); }
}
