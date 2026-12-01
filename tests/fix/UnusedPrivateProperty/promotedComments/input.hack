final class A {
  public function __construct(
    private string $kept, // the kept one
    // the removed one
    private int $removed,
  ) {
    // uses '$removed' only in a comment and a string
    echo '$removed';
  }

  public function getKept(): string {
    return $this->kept;
  }
}

final class B {
  public function __construct(/* first */ private int $removed, private string $kept) {
    echo "{$this->kept}";
  }
}

<<__EntryPoint>>
function main(): void {
  echo (new A(
    'a', // the name
    2, // the number
  ))->getKept();
  $_ = new B(/* one */ 1, 'b');
}
