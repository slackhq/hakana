use namespace Facebook\XHP\Core as x;
use type Facebook\XHP\HTML\span;

xhp class base_field extends x\element {
	attribute
		:Facebook:XHP:HTML:input,
		string help-text;

	<<__Override>>
	protected async function renderAsync(): Awaitable<x\node> {
		return <span />;
	}
}

xhp class labelled_field extends x\element {
	attribute
		:base_field,
		string label @required;

	<<__Override>>
	protected async function renderAsync(): Awaitable<x\node> {
		// `id` comes from Facebook\XHP\HTML\element, the parent of input
		$id = $this->:id ?? 'default';
		// `name` is declared on input itself
		$name = $this->:name ?? '';
		// `help-text` comes through base_field
		$help = $this->:help-text ?? '';
		return <span id={$id}>{$name}{$help}{$this->:label}</span>;
	}
}

final xhp class field_wrapper extends x\element {
	attribute :labelled_field;

	<<__Override>>
	protected async function renderAsync(): Awaitable<x\node> {
		return <span>{$this->:help-text ?? ''}</span>;
	}
}

function render_fields(): void {
	$_ = <base_field id="x" type="text" name="n" required={true} help-text="h" />;
	$_ = <labelled_field id="x" label="l" />;
	$_ = <field_wrapper id="y" class="c" label="l" help-text="h" />;
	$_ = <base_field not-an-attribute="z" />;
	$_ = <labelled_field id="x" />;
	$_ = <field_wrapper />;
}
