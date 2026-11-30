final class A {
  public string $name = '';
}

function foo(A $a, DOMAttr $attr): void {
  echo $a->missing;
  $a->other = 'x';
  echo $attr->missing;
}
