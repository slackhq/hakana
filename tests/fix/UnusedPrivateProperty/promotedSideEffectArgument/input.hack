final class A {
  public function __construct(private int $x, private string $y) {}

  public function getY(): string {
    return $this->y;
  }
}

function get_int(): int {
  return 1;
}

<<__EntryPoint>>
function main(): void {
  echo (new A(get_int(), 'a'))->getY();
  echo (new A(1, 'b'))->getY();
}
