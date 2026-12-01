// `new static` may run either constructor, so Base keeps its signature.
abstract class Base {
  public function __construct(private int $x, private string $y) {}

  public function getY(): string {
    return $this->y;
  }

  public static function make(): this {
    return new static(1, 'a');
  }
}

final class Inherits extends Base {}

final class Overrides extends Base {
  public function __construct(int $x, string $y) {
    parent::__construct($x, $y);
  }
}

// Every class `new $cls` can instantiate runs Base2's constructor.
abstract class Base2 {
  public function __construct(private int $x, private string $y) {}

  public function getY(): string {
    return $this->y;
  }
}

final class Child2 extends Base2 {}

function make2(classname<Base2> $cls): Base2 {
  return new $cls(1, 'a');
}

<<__EntryPoint>>
function main(): void {
  echo Inherits::make()->getY();
  echo Overrides::make()->getY();
  echo make2(Child2::class)->getY();
}
