abstract class Base {
  public function __construct(
    private int $unusedFirst,
    private string $name,
    private int $unusedMiddle,
    private bool $flag,
    private float $unusedLast,
  ) {}

  public function describe(): string {
    return $this->name.($this->flag ? '!' : '');
  }
}

final class Inherits extends Base {
  public static function make(): Inherits {
    return new self(1, 'self', 2, true, 3.0);
  }
}

final class Overrides extends Base {
  public function __construct(string $name) {
    parent::__construct(
      0,
      $name,
      Overrides::DEFAULT,
      false,
      1.5,
    );
  }

  const int DEFAULT = 3;
}

final class Only {
  public function __construct(private int $only) {}
}

final class OnlyWithTrailingComma {
  public function __construct(
    /** the only one */
    private int $only,
  ) {}
}

<<__EntryPoint>>
function main(): void {
  $vals = vec[1, 2];
  echo (new Inherits(1, 'a', $vals[0], true, 0.5))->describe();
  echo (new Overrides('b'))->describe();
  echo Inherits::make()->describe();
  $_ = new Only(4);
  $_ = new OnlyWithTrailingComma(
    5,
  );
}
