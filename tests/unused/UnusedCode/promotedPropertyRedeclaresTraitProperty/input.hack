trait HasQuery {
    protected string $query = '';

    public function path(): string {
        return '/'.$this->query;
    }
}

final class Query {
    use HasQuery;

    public function __construct(protected string $query) {}
}

<<__EntryPoint>>
function main(): void {
    echo (new Query('q'))->path();
}
