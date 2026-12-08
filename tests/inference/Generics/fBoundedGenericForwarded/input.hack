// Passing an F-bounded type parameter on to another F-bounded function
// keeps the parameter, rather than expanding its bound with nested anys.
interface Rel<T> {}

abstract class Model<TA, TSelf> {
    public function loadCount(Rel<TSelf> ...$relations): void {}
}

function load_all<TA, TRelated as Model<TA, TRelated>>(
    vec<TRelated> $models,
    Rel<TRelated> ...$relations
): void {
    foreach ($models as $model) {
        $model->loadCount(...$relations);
    }
}

function forward<TA, TRelated as Model<TA, TRelated>>(
    vec<TRelated> $models,
    Rel<TRelated> ...$relations
): void {
    load_all($models, ...$relations);
}

final class User extends Model<int, User> {}
final class UserRel implements Rel<User> {}
final class PostRel implements Rel<User> {}

function main(): void {
    forward(vec[new User()], new UserRel(), new PostRel());
}
