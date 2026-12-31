// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// `lo` and `hi` compile to the same instructions: with the optimizer solc
/// keeps one of each and names only that one.
library Twins {
    struct Box {
        uint256 value;
    }

    function lo(uint256 x) internal returns (uint256) {
        Box storage box = at();
        for (uint256 i = 0; i < 2; i++) {
            box.value = x;
            box.value = i;
            box.value = 1;
            box.value = 2;
            box.value = 3;
        }
        return x;
    }

    function hi(uint256 y) internal returns (uint256) {
        Box storage box = at();
        for (uint256 j = 0; j < 2; j++) {
            box.value = y;
            box.value = j;
            box.value = 1;
            box.value = 2;
            box.value = 3;
        }
        return y;
    }

    function at() private pure returns (Box storage box) {
        assembly {
            box.slot := 77
        }
    }
}

contract Base {
    uint256 public b;

    constructor(uint256 v) {
        b = v;
    }
}

// Each contract calls `lo(6)`, and `hi(4)` in another kind of place.

contract Argument is Base(Twins.hi(4)) {
    uint256 public q = Twins.lo(6);
}

abstract contract Middle is Base(Twins.hi(4)) {}

contract Inherited is Middle {
    uint256 public q = Twins.lo(6);
}

contract Initial {
    uint256 public q = Twins.lo(6);
    uint256 public p = Twins.hi(4);
}

contract ConstructorModifier is Base {
    uint256 public q = Twins.lo(6);

    constructor() Base(Twins.hi(4)) {}
}

contract ModifierArgument {
    uint256 public q;

    modifier first(uint256 v) {
        q = v;
        _;
    }

    function go() external first(Twins.lo(6)) first(Twins.hi(4)) {}
}

/// The deployed code calls a function that only the creation code mentions.
contract Pointer {
    uint256 public q;
    function(uint256) internal returns (uint256) chosen = Twins.hi;

    function go() external {
        q = Twins.lo(6);
        q = chosen(4);
    }
}

contract PointerFromFunction {
    uint256 public q;
    function(uint256) internal returns (uint256) chosen;

    constructor() {
        chosen = pick();
    }

    function pick() private pure returns (function(uint256) internal returns (uint256)) {
        return Twins.hi;
    }

    function go() external {
        q = Twins.lo(6);
        q = chosen(4);
    }
}

contract OtherPointer {
    uint256 public q;
    function(uint256) internal returns (uint256) chosen = Twins.lo;

    function go() external {
        q = Twins.hi(4);
        q = chosen(6);
    }
}

contract OtherPointerFromFunction {
    uint256 public q;
    function(uint256) internal returns (uint256) chosen;

    constructor() {
        chosen = pick();
    }

    function pick() private pure returns (function(uint256) internal returns (uint256)) {
        return Twins.lo;
    }

    function go() external {
        q = Twins.hi(4);
        q = chosen(6);
    }
}

/// `hi` runs in the creation code alone and `lo` in the deployed code alone, so
/// neither can be taken for the other.
contract Apart is Base(Twins.hi(4)) {
    uint256 public q;

    function go() external {
        q = Twins.lo(6);
    }
}

contract Options {
    uint256 public q;

    function take() external {
        q = 1;
    }

    function go() external {
        q = Twins.lo(6);
        this.take{gas: 100000 + Twins.hi(4)}();
    }
}

contract Listed {
    uint256 public q;
    function() internal returns (uint256)[5] list;

    function one() internal returns (uint256) {
        q = 1;
        return 1;
    }

    function go() external {
        q = Twins.lo(6);
        list[4] = one;
        q = list[Twins.hi(4)]();
    }
}

contract Chosen {
    uint256 public q;

    function one(uint256 v) internal returns (uint256) {
        q = v;
        return v;
    }

    function go() external {
        q = Twins.lo(6);
        q = (q == 6 ? Twins.hi : one)(4);
    }
}

contract Parentheses {
    uint256 public q;

    function go() external {
        q = Twins.lo(6);
        q = (Twins.hi)(4);
    }
}

contract Returned {
    uint256 public q;

    function one() internal returns (uint256) {
        q = 1;
        return 1;
    }

    function pick(uint256 v) internal returns (function() internal returns (uint256)) {
        q = v;
        return one;
    }

    function go() external {
        q = Twins.lo(6);
        q = pick(Twins.hi(4))();
    }
}

contract CallPlaces {
    function argument() external {
        new Argument();
    }

    function inherited() external {
        new Inherited();
    }

    function initial() external {
        new Initial();
    }

    function constructorModifier() external {
        new ConstructorModifier();
    }

    function modifierArgument() external {
        new ModifierArgument().go();
    }

    function pointer() external {
        new Pointer().go();
    }

    function pointerFromFunction() external {
        new PointerFromFunction().go();
    }

    function otherPointer() external {
        new OtherPointer().go();
    }

    function otherPointerFromFunction() external {
        new OtherPointerFromFunction().go();
    }

    function apart() external {
        new Apart().go();
    }

    function options() external {
        new Options().go();
    }

    function listed() external {
        new Listed().go();
    }

    function chosen() external {
        new Chosen().go();
    }

    function parentheses() external {
        new Parentheses().go();
    }

    function returned() external {
        new Returned().go();
    }
}
