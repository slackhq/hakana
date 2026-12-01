function brace_comment(int $a, int $b = 1): int { // about the body
	return $a + $b;
}

function comment_only(int $a, int $b = 1): void {
	// nothing yet
}

function middle(int $a, /* the middle */ int $b = 1, int $c = 2): int { return $a + $b + $c; }

function trailing_comment(
	int $a = 1, // about a
	int $b = 2,
): int {
	// first statement
	return $a + $b;
}

function multiline_default(int $a, string $b = 'a
b'): string {
	return $a.$b;
}

function line(int $a = __LINE__): int {
	return $a;
}

function run(): void {
	echo brace_comment(1);
	comment_only(1);
	echo middle(1, 2);
	echo trailing_comment(1);
	echo multiline_default(1);
	echo line();
}
