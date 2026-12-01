final class InheritsTest {
  public function testIt(): void {
    $i = new Inherits(PHP_INT_MAX, 'test', -1, false, 2.0 * 3.0);
    echo $i->describe();
  }
}
