final class ShapeSource implements HH\ClassAttribute {
    public function __construct(public dict<string, string> $map) {}
}

<<ShapeSource(dict['a' => 'b'])>>
final class Annotated {
    public function foo(): void {}
}

<<__EntryPoint>>
function main(): void {
    (new Annotated())->foo();
}
