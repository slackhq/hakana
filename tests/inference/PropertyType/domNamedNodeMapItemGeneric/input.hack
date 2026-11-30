final class Lit {
  public function f(): void {
    $a = (new DOMElement('a'))->attributes as nonnull;
    $b = $a->item(0) as nonnull;
    echo $b->name;
    echo $b->value;
  }

  public function g(DOMNode $node): string {
    $attrs = $node->attributes;
    if ($attrs is null) {
      return '';
    }
    $attr = $attrs->getNamedItem('href');
    return $attr?->value ?? '';
  }

  public function h(DOMNamedNodeMap<DOMAttr> $map): ?DOMAttr {
    return $map->item(0);
  }

  public function i(DOMNode $node): vec<string> {
    $result = vec[];
    foreach ($node->attributes ?? vec[] as $attribute) {
      if ($attribute is null) {
        continue;
      }
      $result[] = $attribute->name.'="'.($attribute->value ?? '').'"';
    }
    return $result;
  }

  public function j(DOMElement $node): vec<string> {
    $result = vec[];
    $attrs = $node->attributes;
    if ($attrs is nonnull) {
      foreach ($attrs as $_name => $attr_node) {
        $result[] = $attr_node->value ?? '';
      }
    }
    return $result;
  }
}
