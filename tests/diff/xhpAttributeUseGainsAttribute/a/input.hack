use namespace Facebook\XHP\Core as x;

final xhp class wrapper_element extends x\primitive {
	attribute :used_element;

	<<__Override>>
	protected async function stringifyAsync(): Awaitable<string> {
		return $this->:second ?? '';
	}
}

<<__EntryPoint>>
async function main(): Awaitable<void> {
	echo await (<wrapper_element first="a" second="b" />)->toStringAsync();
}
