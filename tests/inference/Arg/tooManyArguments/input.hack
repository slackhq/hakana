<<file: __EnableUnstableFeatures('named_parameters')>>

function takes_two(int $a, int $b = 0): void {}

function takes_rest(int $a, int ...$rest): void {}

function takes_named(int $a, named int $b = 0): void {}

final class Parser {
	public function __construct(private int $a) {}

	public function run(string $s): void {}
}

function main(vec<int> $v): void {
	takes_two(1);
	takes_two(1, 2);
	takes_two(1, 2, 3);
	takes_rest(1, 2, 3, 4);
	takes_rest(1, ...$v);
	takes_named(1, b = 2);
	takes_named(1, 2);
	new Parser(1);
	new Parser(1, 2);
	(new Parser(1))->run('a', 'b');
	$f = (int $x) ==> $x;
	$f(1);
	$f(1, 2);
}
