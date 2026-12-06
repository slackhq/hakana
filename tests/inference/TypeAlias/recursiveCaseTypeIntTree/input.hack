<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

case type IntTree = vec<IntTree> | int;

function make_tree(int $depth, int $elt): IntTree {
  if ($depth === 0) {
    return $elt;
  }
  return vec[make_tree($depth - 1, $elt)];
}

function wrap(IntTree $a, int $depth): IntTree {
  if ($depth > 0) {
    return wrap(vec[$a], $depth - 1);
  } else {
    return $a;
  }
}

function depth(IntTree $a): int {
  if ($a is vec<_>) {
    $depth = 0;
    foreach ($a as $a1) {
      $elt_depth = depth($a1);
      if ($elt_depth > $depth) {
        $depth = $elt_depth;
      }
    }
    return 1 + $depth;
  } else {
    return 0;
  }
}

function depth_b(IntTree $a): int {
  if ($a is int) {
    return 0;
  } else {
    $depth = 0;
    foreach ($a as $a1) {
      $elt_depth = depth_b($a1);
      if ($elt_depth > $depth) {
        $depth = $elt_depth;
      }
    }
    return 1 + $depth;
  }
}

function sum(IntTree $a): int {
  if ($a is int) {
    return $a;
  }
  $total = 0;
  foreach ($a as $child) {
    $total += sum($child);
  }
  return $total;
}
