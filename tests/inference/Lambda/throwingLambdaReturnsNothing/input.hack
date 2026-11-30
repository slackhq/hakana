final class Spy {
    public static ?(function(): int) $f = null;
    public static ?(function(): Awaitable<string>) $g = null;
}

function takes_void(): (function(): void) {
    return () ==> {
        throw new Exception('x');
    };
}

function set_spies(bool $b): void {
    Spy::$f = () ==> {
        throw new Exception('x');
    };
    Spy::$g = async () ==> {
        throw new Exception('x');
    };
    // may return normally, so it is not `nothing`
    Spy::$f = () ==> {
        if ($b) {
            return;
        }
        throw new Exception('x');
    };
}
