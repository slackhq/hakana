use namespace Facebook\XHP\Core as x;

final xhp class MyElement extends x\element {
	attribute
		string kept,
		string url = 'https://example.com', // a comment with a, comma
		enum {
			'',
			'no-referrer',
		} referrerpolicy,
		enum {'get', 'post'} formmethod,
		int required_one @required,
		string kept_too = 'http://x',
		// Legacy
		string name;
	attribute
		string other_kept,
		/* block */ string blocky;

	public function foo(): string {
		return $this->:kept.$this->:kept_too.$this->:other_kept;
	}
}

<<__EntryPoint>>
function bar(): void {
	$a = <MyElement required_one={1} />;
	echo $a->foo();
}
