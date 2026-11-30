final class Log {
    private seq_t $next = SEQ_INITIAL;
    private int $count = 0;

    public function append(): seq_t {
        $seq = $this->next;
        $this->next++;
        ++$this->next;
        $this->next--;
        $this->count++;
        return $seq;
    }

    public function local(seq_t $s): seq_t {
        $s++;
        return $s;
    }

    public function compound(): void {
        // `+=` is checked as `$x = $x + 1`, also by hh
        $this->next += 1;
    }
}
