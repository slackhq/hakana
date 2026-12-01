class Base {
  public function __construct(
    public string $name,
    protected int $unusedProtected,
    public readonly int $unusedPublic = 0,
  ) {}
}

final class Child extends Base {
  public function __construct(string $name) {
    parent::__construct($name, 1, 2);
  }
}

<<__EntryPoint>>
function main(): void {
  echo (new Base('a', 1))->name;
  echo (new Child('b'))->name;
}
