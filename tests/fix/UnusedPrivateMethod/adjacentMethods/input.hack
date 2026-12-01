final class Foo {
	public function used(): void {}

	private function a(): void {}

	private function b(): void {}

	public function alsoUsed(): void {}
}

<<__EntryPoint>>
function main(): void {
	$f = new Foo();
	$f->used();
	$f->alsoUsed();
}
