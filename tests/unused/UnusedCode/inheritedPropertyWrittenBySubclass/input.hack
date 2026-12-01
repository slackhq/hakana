abstract class Layout {
    protected string $billboard_class = '';
    protected static string $title = '';
    protected string $unused = '';

    public function render(): string {
        return 'x';
    }
}

final class SalesPage extends Layout {
    public function configure(): void {
        $this->billboard_class = 'sales';
        static::$title = 'Sales';
    }
}

<<__EntryPoint>>
function main(): void {
    $page = new SalesPage();
    $page->configure();
    echo $page->render();
}
