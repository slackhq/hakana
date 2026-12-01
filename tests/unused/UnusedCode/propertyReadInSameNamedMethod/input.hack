interface GatedGraph {
    public function pastDeadline(): bool;
}

final class GatedMemoryGraph implements GatedGraph {
    public function __construct(private (function(): bool) $pastDeadline) {}

    <<__Override>>
    public function pastDeadline(): bool {
        return ($this->pastDeadline)();
    }
}

final class Record {
    public function __construct(private string $category) {}

    public function category(): string {
        return $this->category;
    }
}

function check(GatedGraph $g): bool {
    return $g->pastDeadline();
}

<<__EntryPoint>>
function main(): void {
    echo check(new GatedMemoryGraph(() ==> true)) ? 'y' : 'n';
    echo (new Record('c'))->category();
}
