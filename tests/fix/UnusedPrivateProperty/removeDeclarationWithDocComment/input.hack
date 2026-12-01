final class Foo {
    // A section comment that stays

    /** Docs for unused */
    <<__LateInit>>
    private static int $unused;
    private string $a = 'x;y', $b = 'z';
    private int $used = 1;
    private ?shape('value' => string, 'timestamp' => string) $shaped;
    private dict<string, vec<int>> $generic = dict[];
    <<Attr('a;b', 2)>>
    private (function(int, string): void) $callable;

    public function bar(): string {
        return $this->a.$this->used;
    }
}

<<__EntryPoint>>
function main(): void {
    $f = new Foo();
    echo $f->bar();
}
