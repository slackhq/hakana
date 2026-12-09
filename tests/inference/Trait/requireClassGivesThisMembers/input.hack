final class C {
    use T;
    private int $x = 1;
}

trait T {
    require class C;

    public function f(): int {
        return $this->x;
    }
}

<<__EntryPoint>>
function main(): void {
    \var_dump((new C())->f());
}
