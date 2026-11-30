final class Fin {
    public function foo(): int {
        return 1;
    }
}

<<__MockClass>>
final class FinMock extends Fin {
    <<__Override>>
    public function foo(): int {
        return 2;
    }
}

final class NotAMock extends Fin {}

function takes_fin(Fin $f): int {
    return $f->foo();
}

function main(): void {
    takes_fin(new FinMock());
    takes_fin(new NotAMock());
}
