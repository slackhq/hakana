final class A {
  public function __construct(public int $used, public readonly int $x) {
    echo $x;
  }
}

<<__EntryPoint>>
function main(): void {
  echo (new A(1, 2))->used;
}
