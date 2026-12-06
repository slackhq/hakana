<<file: __EnableUnstableFeatures('case_types', 'recursive_case_types')>>

case type JsonValue = null | bool | int | float | string
  | vec<JsonValue> | dict<string, JsonValue>;

function encode(JsonValue $value): string {
  if ($value is null) {
    return 'null';
  }
  if ($value is bool) {
    return $value ? 'true' : 'false';
  }
  if ($value is int) {
    return (string)$value;
  }
  if ($value is float) {
    return (string)$value;
  }
  if ($value is string) {
    return '"'.$value.'"';
  }
  if ($value is vec<_>) {
    $parts = vec[];
    foreach ($value as $item) {
      $parts[] = encode($item);
    }
    return '['.HH\Lib\Str\join($parts, ',').']';
  }
  $parts = vec[];
  foreach ($value as $key => $item) {
    $parts[] = '"'.$key.'":'.encode($item);
  }
  return '{'.HH\Lib\Str\join($parts, ',').'}';
}

function count_strings(JsonValue $value): int {
  if ($value is string) {
    return 1;
  }
  if ($value is vec<_>) {
    return HH\Lib\Math\sum(HH\Lib\Vec\map($value, $item ==> count_strings($item)));
  }
  if ($value is dict<_, _>) {
    $total = 0;
    foreach ($value as $item) {
      $total += count_strings($item);
    }
    return $total;
  }
  return 0;
}

function first_name(JsonValue $value): ?string {
  if ($value is dict<_, _>) {
    $name = $value['name'] ?? null;
    if ($name is string) {
      return $name;
    }
  }
  return null;
}

function make(): JsonValue {
  return dict[
    'name' => 'a',
    'tags' => vec['b', 'c'],
    'nested' => dict['depth' => 1, 'ratio' => 1.5, 'ok' => true, 'none' => null],
  ];
}

function make_bad(): JsonValue {
  return dict['when' => new DateTime()];
}

function takes_string(string $_s): void {}

function not_narrowed(JsonValue $value): void {
  takes_string($value);
  if ($value is vec<_>) {
    foreach ($value as $item) {
      takes_string($item);
    }
  }
}
