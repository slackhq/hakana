abstract class Entity {
	abstract public static function getSchema(): string;

	/** Docs for render */
	abstract public function render(): string;
}

final class Used extends Entity {
	<<__Override>>
	public static function getSchema(): string {
		return 'u';
	}

	<<__Override>>
	public function render(): string {
		return 'u';
	}
}

final class AlsoUsed extends Entity {
	<<__Override, __Memoize>>
	public static function getSchema(): string {
		return 'a';
	}

	<<__Override>>
	public function render(): string {
		return 'a';
	}
}

final class Unused extends Entity {
	<<__Override>>
	public static function getSchema(): string {
		return 'x';
	}

	<<__Override>>
	public function render(): string {
		return 'x';
	}
}

interface HasName {
	public function name(): string;
}

final class Named implements HasName {
	<<__Override>>
	public function name(): string {
		return 'n';
	}
}

function render_any(Entity $e): string {
	return $e->render();
}

<<__EntryPoint>>
function main(): void {
	echo Used::getSchema();
	echo AlsoUsed::getSchema();
	echo render_any(new Unused());
	$n = new Named();
	echo $n is HasName ? 'y' : 'n';
}
