const string APP_KEY = 'drive';

function plain(?dict<string, string> $x): ?string {
    return $x['k'];
}

function unidentifiedKey(?dict<string, string> $x): ?string {
    return $x[APP_KEY];
}

function insideCoalesceRight(?dict<string, string> $x, ?string $y): ?string {
    return $y ?? $x['k'];
}

function afterIsNull(?(string, int) $error): void {
    invariant($error is null, 'failed: %s (%d)', $error[0], $error[1]);
}
