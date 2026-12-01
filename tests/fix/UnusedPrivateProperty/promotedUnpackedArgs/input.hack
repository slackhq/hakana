final class A {
  public function __construct(private string $y, private int ...$x) {}

  public function getY(): string {
    return $this->y;
  }
}

final class B {
  public function __construct(private int $x, private string $y) {}

  public function getY(): string {
    return $this->y;
  }
}

<<__EntryPoint>>
function main(): void {
  echo (new A('a', 1, 2))->getY();
  $args = tuple(1, 'b');
  echo (new B(...$args))->getY();
}
