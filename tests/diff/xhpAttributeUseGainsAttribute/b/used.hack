use namespace Facebook\XHP\Core as x;

xhp class used_element extends x\primitive {
	attribute string first, string second;

	<<__Override>>
	protected async function stringifyAsync(): Awaitable<string> {
		return $this->:first ?? '';
	}
}
