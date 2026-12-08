abstract class Grammar {
    use CompilesPaths;

    public function compile(string $path): string {
        return $this->wrapPath($path);
    }
}

trait CompilesPaths {
    require extends Grammar;

    protected function wrapPath(string $path): string {
        return '"'.$path.'"';
    }

    protected function unwrapPath(string $path): string {
        return $path;
    }
}

final class SqliteGrammar extends Grammar {}

<<__EntryPoint>>
function main(): void {
    echo (new SqliteGrammar())->compile('a');
}
