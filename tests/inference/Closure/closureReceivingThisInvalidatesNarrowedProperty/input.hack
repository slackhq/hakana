final class A {
    private bool $flag = false;

    public function run((function(A): void) $f): bool {
        $this->flag = false;
        $f($this);
        if ($this->flag) return true;
        return false;
    }

    public function runNested(): bool {
        $this->flag = false;
        $mutate = () ==> { $this->flag = true; };
        $callback = () ==> $mutate();
        $callback();
        if ($this->flag) return true;
        return false;
    }

    public function set(): void {
        $this->flag = true;
    }
}

<<__EntryPoint>>
function main(): void {
    $a = new A();
    \var_dump($a->run($x ==> $x->set()), $a->runNested());
}
