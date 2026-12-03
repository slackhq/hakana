abstract class Policy {}

interface Sampling {
	public static function check(int $a): void;
}

interface OptionalSampling extends Sampling {
	public static function check(int $a, bool $log = true): void;
}

final class Basic extends Policy implements Sampling {
	public static function check(int $a): void {}
}

function main(Policy $policy): void {
	if ($policy is Sampling) {
		if ($policy is OptionalSampling) {
			$policy::check(1, false);
			$policy->check(1, false);
		}
	}
}
