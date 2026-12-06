<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

// HHVM rejects a type alias that refers to itself with no case type involved
type Cyclic = vec<Cyclic>;
type CyclicA = shape('b' => ?CyclicB);
type CyclicB = shape('a' => ?CyclicA);
type Direct = Direct;
newtype Opaque = vec<Opaque>;

// each use has bigger type arguments than the last
case type Growing<T> = vec<Growing<vec<T>>> | T;
case type GrowingToo<T> = vec<GrowingToo<vec<T>>> | T;

function cyclic(Cyclic $c): int {
  $depth = 0;
  foreach ($c as $child) {
    $depth = 1 + cyclic($child);
  }
  return $depth;
}

function cyclic_shapes(CyclicA $a): ?CyclicA {
  $b = $a['b'];
  if ($b is null) {
    return null;
  }
  return $b['a'];
}

function direct(Direct $d): Direct {
  return $d;
}

function opaque(Opaque $o): Opaque {
  foreach ($o as $child) {
    return $child;
  }
  return $o;
}

function growing(Growing<int> $g): GrowingToo<int> {
  if ($g is int) {
    return $g;
  }
  foreach ($g as $child) {
    takes_growing($child);
  }
  return $g;
}

function takes_growing(Growing<vec<int>> $_g): void {}
