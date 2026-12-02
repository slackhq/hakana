final class A {
    /* HAKANA_FIXME[UnusedPrivateProperty] */
    private int $suppressed = 0;
    private int $reported = 0;

    /* HAKANA_FIXME[UnusedPublicOrProtectedProperty] */
    public int $suppressed_public = 0;

    /* HAKANA_FIXME[UnusedPrivateProperty] some reason */
    public function __construct(private int $promoted_on_one_line) {}

    public function foo(): void {}
}

final class B {
    public function __construct(
        /* HAKANA_FIXME[UnusedPrivateProperty] */
        private int $suppressed,
        private int $reported,
        /* HAKANA_FIXME[UnusedPrivateProperty] */
        private ?shape('a' => int)
            $multiline,
    ) {}

    public function foo(): void {}
}

<<__EntryPoint>>
function main(): void {
    (new A(1))->foo();
    (new B(1, 2, null))->foo();
}
