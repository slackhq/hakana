interface HasRel<TR> {
  public static function relation<T>(\HH\EnumClass\Label<TR, T> $label): T;
}

interface AnyModel {}

final class Rel<-TModel> {
  public function __construct(public string $name)[] {}
}

trait Rels<TR> {
  abstract public static function relation<T>(
    \HH\EnumClass\Label<TR, T> $label,
  ): T;
}

abstract class Base<TModel, TR> implements HasRel<TR>, AnyModel {
  use Rels<TR>;

  // (1) Static call through a type parameter bounded by Base<_, TOR>, inside
  // Base, when relation() is declared in a trait: Hakana checks the label
  // against Base's own TR instead of TOR.
  public function viaOther<TOther as Base<TOther, TOR>, TOR>(
    TOther $other,
    \HH\EnumClass\Label<TOR, Rel<TOther>> $label,
  ): string {
    return $other::relation($label)->name;
  }
}

enum class PostRels: Rel<Post> {
  Rel<Post> author = new Rel('author');
}

final class Post extends Base<Post, PostRels> {
  <<__Override>>
  public static function relation<T>(
    \HH\EnumClass\Label<PostRels, T> $label,
  ): T {
    return PostRels::valueOf($label);
  }
}

final class Coll<TModel as AnyModel> {
  public function __construct(private TModel $first) {}

  // (2) Static call on a value whose HasRel bound comes from a method-level
  // where constraint: Hakana looks the method up on the class-level bound
  // (NonExistentMethod AnyModel::relation), and through an instance the
  // result is any. Passing $this->first to a HasRel<TR> parameter works.
  public function viaClass<TR>(
    class<TModel> $class,
    \HH\EnumClass\Label<TR, Rel<TModel>> $label,
  ): string where TModel as HasRel<TR> {
    return $class::relation($label)->name;
  }

  public function viaInstance<TR>(
    \HH\EnumClass\Label<TR, Rel<TModel>> $label,
  ): string where TModel as HasRel<TR> {
    $first = $this->first;
    return $first::relation($label)->name;
  }

  // (3) A label of TRR, which only TRelated's bound names, where TRelated is
  // inferred from a function reference: Hakana infers TRelated as its bound.
  // Explicit type arguments (viaTarget<Post, _>) are accepted.
  public function viaTarget<TRelated as HasRel<TRR>, TRR>(
    (function(): TRelated) $target,
    \HH\EnumClass\Label<TRR, Rel<TRelated>> $label,
  ): string {
    $model = $target();
    return $model::relation($label)->name;
  }
}

function post(): Post {
  return new Post();
}

<<__EntryPoint>>
function main(): void {
  $post = new Post();
  echo $post->viaOther($post, #author);
  $c = new Coll(new Post());
  echo $c->viaClass(Post::class, #author);
  echo $c->viaInstance(#author);
  echo $c->viaTarget(post<>, #author);
  echo $c->viaTarget(() ==> new Post(), #author);
  echo $c->viaTarget<Post, _>(post<>, #author);
}
