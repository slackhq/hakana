final class A {
  /**
   * Docs for the constructor
   */
  public function __construct(
    // the first one
    private int $first,
    private string $kept,
    /**
     * the last one
     */
    private int $last = 5,
  ) {
    echo 'constructed';
  }

  public function getKept(): string {
    return $this->kept;
  }
}

final class B {
  public function __construct(private string $kept, private int $removed) {}

  public function getKept(): string {
    return $this->kept;
  }
}

<<__EntryPoint>>
function main(): void {
  echo (new A(1, 'a'))->getKept();
  echo (new A(
    1,
    'a',
    2,
  ))->getKept();
  echo (new A(/* first */ 1, 'b', 3))->getKept();
  echo (new B('b', 1))->getKept();
}
