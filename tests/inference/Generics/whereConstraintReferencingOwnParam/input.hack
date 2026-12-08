// A method's `where` constraint that refers back to the class's own type
// parameter overflowed the stack once the body called a method on it.
abstract class Model<TModel> {
    abstract public function key(): int;
}

final class Coll<TModel> {
    public function __construct(private TModel $item) {}

    public function keys(): int where TModel as Model<TModel> {
        return $this->item->key();
    }
}

final class User extends Model<User> {
    <<__Override>>
    public function key(): int {
        return 1;
    }
}

function main(): int {
    return (new Coll(new User()))->keys();
}
