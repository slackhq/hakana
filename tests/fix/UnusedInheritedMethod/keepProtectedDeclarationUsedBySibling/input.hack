abstract class Provider {
	abstract protected function getValue(): string;
}

abstract class Value extends Provider {
	public function __construct(private string $value) {}

	<<__Override>>
	protected function getValue(): string {
		return $this->value;
	}
}

final class Key extends Value {}

final class Service extends Provider {
	public function encrypt(Value $key): string {
		return $key->getValue();
	}

	<<__Override>>
	protected function getValue(): string {
		throw new Exception('not a value');
	}
}

<<__EntryPoint>>
function main(): void {
	echo (new Service())->encrypt(new Key('k'));
}
