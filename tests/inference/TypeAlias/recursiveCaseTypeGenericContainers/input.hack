<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

use namespace HH\Lib\{C, Dict, Vec};

case type Expr = int | Add | Box<Expr> | (function(): Expr);

final class Add {
  public function __construct(public Expr $left, public Expr $right) {}
}

final class Box<T> {
  public function __construct(private T $value) {}

  public function get(): T {
    return $this->value;
  }
}

function evaluate(Expr $expr): int {
  if ($expr is int) {
    return $expr;
  }
  if ($expr is Add) {
    return evaluate($expr->left) + evaluate($expr->right);
  }
  if ($expr is Box<_>) {
    return evaluate($expr->get());
  }
  return evaluate($expr());
}

function build(): Expr {
  return new Add(1, new Box(new Add(2, () ==> 3)));
}

function build_bad(): Expr {
  return new Box('a');
}

case type Tree = vec<Tree> | dict<string, Tree> | string;

function leaves(Tree $tree): vec<string> {
  if ($tree is string) {
    return vec[$tree];
  }
  return Vec\flatten(Vec\map($tree, $child ==> leaves($child)));
}

function first_leaf(Tree $tree): ?string {
  if ($tree is string) {
    return $tree;
  }
  $first = C\first($tree);
  if ($first is null) {
    return null;
  }
  return first_leaf($first);
}

function keyed_children(Tree $tree): dict<string, Tree> {
  if ($tree is dict<_, _>) {
    return Dict\filter($tree, $child ==> !($child is string));
  }
  return dict[];
}

function child_or_default(Tree $tree, string $key): Tree {
  if ($tree is dict<_, _>) {
    return $tree[$key] ?? 'none';
  }
  return $tree;
}

async function load(): Awaitable<Tree> {
  await HH\Asio\later();
  return vec['a', dict['b' => 'c']];
}

async function first_loaded(): Awaitable<string> {
  $tree = await load();
  if ($tree is vec<_>) {
    $first = $tree[0];
    if ($first is string) {
      return $first;
    }
    return 'nested';
  }
  return 'other';
}

function wrong_leaf(Tree $tree): int {
  if ($tree is vec<_>) {
    foreach ($tree as $child) {
      if ($child is vec<_> || $child is dict<_, _>) {
        continue;
      }
      return $child;
    }
  }
  return 0;
}
