final class ParamAttr implements HH\ParameterAttribute {
  public function __construct() {}
}

final class A {
  private int $doubled;

  public function __construct(
    private int $x,
    <<ParamAttr>> private readonly string $y,
    /* keep me */ private ?int $z = null,
  ) {
    $this->doubled = $x * 2;
    echo $y;
    echo "{$z}";
  }

  public function getDoubled(): int {
    return $this->doubled;
  }
}

<<__EntryPoint>>
function main(): void {
  echo (new A(1, 'a'))->getDoubled();
}
