final class A {
  public function __construct(public int $used, protected int $x) {}
}

<<__EntryPoint>>
function main(): void {
  $i = 0;
  echo (new A(1, $i++))->used;
}
