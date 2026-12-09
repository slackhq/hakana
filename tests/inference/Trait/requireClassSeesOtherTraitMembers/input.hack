trait Q {
    public ?string $queue = null;

    public function withOptions(): this {
        return $this;
    }
}

final class C {
    use Q;
    use T;
}

trait T {
    require class C;

    public function f(): ?string {
        $this->withOptions();
        return $this->queue;
    }
}

<<__EntryPoint>>
function main(): void {
    \var_dump((new C())->f());
}
