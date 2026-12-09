abstract class Base {
    private int $x = 1;
}

trait T {
    require extends Base;

    public function f(): int {
        return $this->x;
    }
}

final class Child extends Base {
    use T;
}
