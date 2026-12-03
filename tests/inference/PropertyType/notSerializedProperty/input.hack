final class Checker {}

final class Slackfill {
	<<\Hakana\NotSerialized>>
	private ?Checker $checker = null;

	<<\Hakana\NotSerialized>>
	private ?Checker $no_default;

	<<\Hakana\NotSerialized>>
	private Checker $not_nullable;

	<<\Hakana\NotSerialized>>
	private ?Checker $set_in_constructor = null;

	public function __construct(
		<<\Hakana\NotSerialized>> private ?Checker $promoted,
	) {
		$this->not_nullable = new Checker();
		$this->set_in_constructor = new Checker();
	}

	public function getChecker(): Checker {
		$checker = $this->checker;
		if ($checker is null) {
			$checker = new Checker();
			$this->checker = $checker;
		}
		return $checker;
	}

	public function use(): void {
		echo $this->no_default is null ? 'a' : 'b';
		echo $this->set_in_constructor is null ? 'a' : 'b';
		echo $this->promoted is null ? 'a' : 'b';
	}
}
