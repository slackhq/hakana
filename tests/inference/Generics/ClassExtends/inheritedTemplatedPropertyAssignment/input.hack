type base_t = shape(?'a' => int, ...);
type args_base_t = shape(?'prevent_auto_complete' => bool, ...);
type row_t = shape('a' => int, 'b' => string);
type args_t = shape(?'prevent_auto_complete' => bool, 'c' => string);

abstract class DataTransferStep<T as base_t, Tu as args_base_t> {
	protected T $migration;
	protected Tu $args;

	public function __construct(T $migration, Tu $args) {
		$this->migration = $migration;
		$this->args = $args;
	}
}

abstract class MigrationStep extends DataTransferStep<row_t, args_t> {
	protected function offsetWrite(): void {
		$this->args['prevent_auto_complete'] = true;
	}

	protected function plainWrite(row_t $r): void {
		$this->migration = $r;
	}

	protected function plainWriteArgs(args_t $a): void {
		$this->args = $a;
	}
}

final class EnterpriseStep extends MigrationStep {
	public function plainWriteInGrandchild(row_t $r): void {
		$this->migration = $r;
	}

	public function offsetWriteInGrandchild(): void {
		$this->args['prevent_auto_complete'] = true;
	}

	public function badWrite(): void {
		$this->migration = shape('a' => 'not an int', 'b' => 'b');
	}
}

final class BadOffsetStep extends MigrationStep {
	public function badOffsetWrite(): void {
		$this->args['c'] = 5;
	}
}

abstract class GenericStep<T2 as row_t> extends DataTransferStep<T2, args_t> {
	protected function writeT2(T2 $r): void {
		$this->migration = $r;
		$this->args['prevent_auto_complete'] = true;
	}

	protected function writeConcrete(row_t $r): void {
		$this->migration = $r;
	}
}
