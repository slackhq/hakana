function fill(\HH\Lib\Ref<?(string, int)> $source): void {
    $source->value = tuple('a', 1);
}

function inCondition(): ?string {
    $source = new \HH\Lib\Ref(null);
    fill($source);
    $alternate = $source->value;
    if ($alternate is nonnull && $alternate[1] > 0) {
        return $alternate[0];
    }
    return null;
}

function inTernary(): ?string {
    $source = new \HH\Lib\Ref(null);
    fill($source);
    $alternate = $source->value;
    return $alternate is nonnull ? $alternate[0] : null;
}

function afterInvariant(): string {
    $source = new \HH\Lib\Ref(null);
    fill($source);
    $alternate = $source->value;
    invariant($alternate is nonnull, 'filled');
    return $alternate[0];
}
