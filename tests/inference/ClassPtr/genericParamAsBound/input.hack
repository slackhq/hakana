abstract class Base { abstract public static function make(): this; }

function make<T as Base>(class<T> $class): T {
    return $class::make();
}

function forward<TB as Base>(class<TB> $class): TB {
    return make<TB>($class);
}

function forward_inferred<TB as Base>(class<TB> $class): TB {
    return make($class);
}

function takes_base(class<Base> $class): void {}

function widen<TB as Base>(class<TB> $class): void {
    takes_base($class);
}

final class Other {}

function takes_other(class<Other> $class): void {}

function widen_wrongly<TB as Base>(class<TB> $class): void {
    takes_other($class);
}

function parse_enum<T as arraykey>(arraykey $value, enum<T> $enum_class): ?T {
    return null;
}

function forward_enum<TEnum as arraykey>(arraykey $value, enum<TEnum> $enum_class): ?TEnum {
    return parse_enum<TEnum>($value, $enum_class);
}

function forward_enum_inferred<TEnum as arraykey>(arraykey $value, enum<TEnum> $enum_class): ?TEnum {
    return parse_enum($value, $enum_class);
}

final class Parser {
    public function parse<T as arraykey>(arraykey $value, enum<T> $enum_class): ?T {
        return null;
    }

    public function forward<TEnum as arraykey>(arraykey $value, enum<TEnum> $enum_class): ?TEnum {
        return $this->parse<TEnum>($value, $enum_class);
    }

    public function forwardWrongly<TEnum as arraykey>(arraykey $value, enum<TEnum> $enum_class): ?int {
        return $this->parse<TEnum>($value, $enum_class);
    }
}
