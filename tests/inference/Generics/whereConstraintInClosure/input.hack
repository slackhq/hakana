final class Box<TA, TB> {
    public function __construct(private TA $a) {}

    public function viaClosure(): TB where TA as TB {
        $f = (TA $x): TB ==> $x;
        return $f($this->a);
    }

    public function viaAsyncClosure(): Awaitable<TB> where TA as TB {
        $f = async (TA $x): Awaitable<TB> ==> {
            return $x;
        };
        return $f($this->a);
    }

    public function viaNestedClosure(): TB where TA as TB {
        $f = (TA $x): TB ==> {
            $g = (TA $y): TB ==> $y;
            return $g($x);
        };
        return $f($this->a);
    }

    public function unconstrained(): TB {
        $f = (TA $x): TB ==> $x;
        return $f($this->a);
    }
}

function via_function_closure<TA, TB>(TA $a): TB where TA as TB {
    $f = (TA $x): TB ==> $x;
    return $f($a);
}
