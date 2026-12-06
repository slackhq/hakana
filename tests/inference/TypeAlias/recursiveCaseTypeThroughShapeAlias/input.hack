<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

type Tree<T> = shape(
  'data' => T,
  'children' => vec<Forest<T>>,
);

case type Forest<T> = Tree<T> | null;

function get_data<T>(Tree<T> $tree): T {
  return $tree['data'];
}

function count_trees<T>(Forest<T> $forest): int {
  if ($forest is null) {
    return 0;
  }
  $count = 1;
  foreach ($forest['children'] as $child) {
    $count += count_trees($child);
  }
  return $count;
}

function leaf(string $data): Tree<string> {
  return shape('data' => $data, 'children' => vec[]);
}

function make(): Forest<string> {
  return shape(
    'data' => 'root',
    'children' => vec[leaf('a'), null, shape('data' => 'b', 'children' => vec[leaf('c')])],
  );
}

function make_bad(): Forest<string> {
  return shape(
    'data' => 'root',
    'children' => vec[shape('data' => 1, 'children' => vec[])],
  );
}

function first_grandchild_data(Tree<int> $tree): ?int {
  $child = $tree['children'][0] ?? null;
  if ($child is null) {
    return null;
  }
  $grandchild = $child['children'][0] ?? null;
  return $grandchild is null ? null : $grandchild['data'];
}

function wrong_data(Tree<int> $tree): string {
  $child = $tree['children'][0];
  if ($child is nonnull) {
    return $child['data'];
  }
  return '';
}
