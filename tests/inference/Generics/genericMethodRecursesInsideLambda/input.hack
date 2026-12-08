// A generic method calling itself from inside a lambda keeps its own type
// argument; direct recursion already does.
final class Column<T> {}

final class Q<TFields> {
    public function between<T as ?num>(
        HH\EnumClass\Label<TFields, Column<T>> $column,
        T $values,
        bool $or = false,
    ): this {
        if ($or) {
            return $this->group($b ==> $b->between($column, $values));
        }
        return $this;
    }

    private function group((function(this): Q<TFields>) $f): this {
        $f($this);
        return $this;
    }
}

enum class Fields: Column<mixed> {
    Column<int> score = new Column();
}

function main(): void {
    (new Q<Fields>())->between(Fields#score, 1, true);
}
