<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

case type A = A;
case type B = ?B;

case type C = D;
type D = C;

case type E = F;
case type F = G;
case type G = E;

case type H = I;
case type I = ?H;

case type M = M | int;

case type ViaConstant = ?HasConstant::T;

abstract final class HasConstant {
  const type T = ViaConstant;
}

// guarded: these are fine
case type Guarded = vec<Guarded> | int;
case type GuardedShape = shape('next' => ?GuardedShape);
case type GuardedTuple = (int, GuardedTuple) | null;
case type GuardedClass = Box<GuardedClass> | int;

final class Box<T> {
  public function __construct(public T $value) {}
}

function takes_b(B $b): void {}

function uses_b(): void {
  takes_b(null);
}

function takes_m(M $m): int {
  return $m;
}
