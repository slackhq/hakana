final class Column<TFields, T> {}

abstract class Builder<TFields> {
    public function where<T>(Column<TFields, T> $key, T $value): this {
        return $this;
    }

    public function join<TJoined>(
        Builder<TJoined> $table,
        (function(JoinClause<TFields, TJoined>): mixed) $first,
    ): this {
        return $this;
    }

    public function joinWhere<TJoined, T>(
        Builder<TJoined> $table,
        Column<TJoined, T> $first,
        T $value,
    ): this {
        return $this->join(
            $table,
            $join ==> {
                $join->where($first, $value);
            },
        );
    }

    public function joinWhereDirect<TJoined, T>(
        JoinClause<TFields, TJoined> $join,
        Column<TJoined, T> $first,
        Column<TFields, T> $own,
        T $value,
    ): void {
        $join->where($first, $value);
        $join->where($own, $value);
    }
}

final class JoinClause<TParentFields, TFields> extends Builder<TFields> {}

function join_where_outside<TFields, TJoined, T>(
    JoinClause<TFields, TJoined> $join,
    Column<TJoined, T> $first,
    T $value,
): void {
    $join->where($first, $value);
}

function join_where_outside_wrongly<TFields, TJoined, T>(
    JoinClause<TFields, TJoined> $join,
    Column<TFields, T> $own,
    T $value,
): void {
    $join->where($own, $value);
}
