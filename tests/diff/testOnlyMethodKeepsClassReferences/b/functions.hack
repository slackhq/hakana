function changed(?int $p = null): int {
    return 2;
}

function callee(): int {
    return 1;
}

final class K {
    public static function make(): int {
        return 3;
    }
}
