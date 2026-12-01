final class A {
  public function __construct(private int $x, private string $y) {}

  public function setX(int $x): void {
    $this->x = $x;
  }

  public function getY(): string {
    return $this->y;
  }
}

<<__EntryPoint>>
function main(): void {
  $a = new A(1, 'a');
  $a->setX(2);
  echo $a->getY();
}
