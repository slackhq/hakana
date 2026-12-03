final class PropAttr implements \HH\PropertyAttribute {}

final class A {
	<<PropAttr>>
	public ?int $x = null;
}

<<__EntryPoint>>
function main(): void {
	$a = new A();
	echo $a->x;
}
