abstract class Base {
    private int $count = 0;

    public static function make(): Child {
        $c = new Child();
        $c->count = 5;
        return $c;
    }

    public function compare(mixed $other): int {
        if ($other is Child) {
            return $other->count + $this->count;
        }
        return 0;
    }

    public function fromThis(): int {
        if ($this is Child) {
            return $this->count;
        }
        return 0;
    }
}

final class Child extends Base {
    public function readParentPrivate(): int {
        return $this->count;
    }
}

final class Unrelated {
    public function f(Child $c): int {
        return $c->count;
    }
}
