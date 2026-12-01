use namespace Facebook\XHP\Core as x;

abstract xhp class base_svg extends x\element {
	attribute
		string fill_rule,
		string spread_only,
		string unused;
}

final xhp class svg_path extends base_svg {
	attribute string d;
}

final xhp class wrapper extends x\element {
	attribute string spread_only;
}

<<__EntryPoint>>
function bar(): void {
	$a = <svg_path d="M0" fill_rule="evenodd" />;
	$w = <wrapper spread_only="x" />;
	$b = <svg_path {...$w} />;
}
