<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

case type A = vec<A> | int;
case type B = vec<B> | int;
case type Wider = vec<Wider> | int | string;
case type Other = vec<Other> | string;

function takes_a(A $_a): void {}
function takes_b(B $_b): void {}
function takes_wider(Wider $_w): void {}
function takes_other(Other $_o): void {}
function takes_vec_of_b(vec<B> $_b): void {}

function test(A $a, B $b, vec<A> $va, Wider $wider): void {
  // the same type under two names
  takes_b($a);
  takes_a($b);
  takes_vec_of_b($va);

  // every A is a Wider, not the other way round
  takes_wider($a);
  takes_a($wider);

  // an A is not an Other: an int is not
  takes_other($a);
}

case type Lst<+T> = (T, Lst<T>) | null;
case type InvLst<T> = (T, InvLst<T>) | null;

function takes_arraykeys(Lst<arraykey> $_l): void {}
function takes_ints(Lst<int> $_l): void {}
function takes_inv_arraykeys(InvLst<arraykey> $_l): void {}

function lists(Lst<int> $ints, Lst<arraykey> $arraykeys, InvLst<int> $inv_ints): void {
  takes_arraykeys($ints);
  takes_ints($arraykeys);
  takes_arraykeys(tuple(1, tuple('a', null)));
  takes_ints(tuple(1, tuple('a', null)));
  takes_inv_arraykeys($inv_ints);
}

function length<T>(Lst<T> $list): int {
  $length = 0;
  while ($list is nonnull) {
    list($_, $list) = $list;
    $length++;
  }
  return $length;
}

function head_or<T>(Lst<T> $list, T $default): T {
  if ($list is null) {
    return $default;
  }
  return $list[0];
}

function second_or(Lst<string> $list, string $default): string {
  if ($list is null) {
    return $default;
  }
  $rest = $list[1];
  if ($rest is null) {
    return $default;
  }
  return $rest[0];
}
