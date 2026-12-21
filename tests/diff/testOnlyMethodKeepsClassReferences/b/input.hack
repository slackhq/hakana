<<__EntryPoint>>
function main(): void {
    echo C::prod();
}

final class C {
    public static function prod(): int {
        return changed();
    }

    // The only caller of `callee` and of `K::make`. Not analyzed again when
    // `changed` changes, but `C` and `C::prod` are.
    <<Hakana\TestOnly>>
    public static function t(): int {
        return callee() + K::make();
    }
}
