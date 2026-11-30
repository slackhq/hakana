function foo(string $html): string {
  $img_temp = new SimpleXMLElement($html);
  $img_attributes = $img_temp->attributes() as nonnull;
  $img_src = $img_attributes->src->__toString();
  $img_attributes->src = 'x';
  return $img_src;
}

function bar(SimpleXMLElement $el): SimpleXMLElement {
  return $el->child;
}
