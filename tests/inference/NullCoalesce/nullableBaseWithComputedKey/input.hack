function castOfCoalesceKey(?dict<string, string> $record, dict<string, mixed> $as_dict): ?string {
    return $record[(string)($as_dict['value'] ?? '')] ?? null;
}

function nestedCoalesces(
    dict<string, dict<string, ?dict<string, vec<string>>>> $meta,
    shape('object_type' => string, 'field' => string) $target,
): vec<string> {
    return (($meta[$target['object_type']] ?? null)[$target['field']] ?? null)['referenceToInfos'] ?? vec[];
}

function coalesceBaseWithFetchKey(
    shape(?'previous_values' => dict<string, string>) $proposal,
    shape('id' => string) $update,
): ?string {
    return ($proposal['previous_values'] ?? null)[$update['id']] ?? null;
}
