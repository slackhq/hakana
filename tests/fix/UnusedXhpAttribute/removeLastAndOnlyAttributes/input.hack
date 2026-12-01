use namespace Facebook\XHP\Core as x;

final xhp class MyElement extends x\element {
	attribute string alone = '';
	attribute
		string kept = '',
		string last_one = '';
	attribute
		string also_alone = '';

	public function foo(): string {
		return $this->:kept;
	}
}

<<__EntryPoint>>
function bar(): void {
	$a = <MyElement />;
	echo $a->foo();
}
