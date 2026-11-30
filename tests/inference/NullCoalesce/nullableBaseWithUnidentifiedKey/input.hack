const string APP_KEY = 'drive';

function stringInterpolationKey(?shape('data' => dict<string, string>) $execution, string $step_id): ?string {
    return $execution['data']["steps.$step_id.id"] ?? null;
}

function globalConstantKey(?dict<string, dict<int, bool>> $opts): bool {
    return $opts['non_fatal_query_errors'][\PHP_INT_MAX] ?? false;
}

function globalConstantKeyOnly(?dict<string, dict<string, int>> $counts): dict<string, int> {
    return $counts[APP_KEY] ?? dict[];
}

function nullLiteralBase(arraykey $k): mixed {
    return null[$k] ?? null;
}
