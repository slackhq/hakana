use namespace Facebook\XHP\Core as x;

final xhp class MyElement extends x\element {
	attribute
		string read_by_name = '',
		string set_by_name = '',
		string checked_by_name = '',
		string unused = '';
}

<<__EntryPoint>>
function bar(): void {
	$a = <MyElement />;
	$a->setAttribute('set_by_name', 'x');
	echo $a->getAttribute('read_by_name');
	if ($a->isAttributeSet('checked_by_name')) {}
}
