<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

case type A = vec<A>;

function make_A_rec(int $depth): A {
  if ($depth === 0) {
    return vec[];
  }
  return vec[make_A_rec($depth - 1)];
}

function make_A_rec2(A $a, int $depth): A {
  if ($depth > 0) {
    return make_A_rec2(vec[$a], $depth - 1);
  } else {
    return $a;
  }
}

function make_A(int $depth): A {
  return make_A_rec2(vec[], $depth);
}

function is_empty(A $a): bool {
  foreach ($a as $_) {
    return false;
  }
  return true;
}

function depth(A $a): int {
  if (is_empty($a)) {
    return 0;
  }
  return 1 + depth($a[0]);
}

function depth2(A $a): int {
  $depth = 0;
  foreach ($a as $a1) {
    $elt_depth = depth2($a1);
    if ($elt_depth > $depth) {
      $depth = $elt_depth;
    }
  }
  return 1 + $depth;
}

function not_a_tree(): A {
  return vec[vec[], vec[vec[1]]];
}
