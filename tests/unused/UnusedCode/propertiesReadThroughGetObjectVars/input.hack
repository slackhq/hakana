abstract class Handler {
	private int $handler_private = 1;

	public function getArgs(): mixed {
		$vars = get_object_vars($this);
		return $vars['args'] ?? null;
	}
}

final class SendHandler extends Handler {
	public function __construct(
		public shape('id' => int) $args,
		protected int $retries,
		private string $private_unused,
	) {}
}

final class Unrelated {
	public function __construct(public int $never_read) {}
}

<<__EntryPoint>>
function main(): void {
	$h = new SendHandler(shape('id' => 1), 2, 'x');
	echo $h->getArgs() is nonnull ? 'y' : 'n';
	$u = new Unrelated(1);
	var_dump($u);
}
