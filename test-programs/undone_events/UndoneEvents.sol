// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// Emits events in calls that fail and in calls that succeed.
contract UndoneEvents {
    event Said(uint256 number);

    function say(uint256 number, bool fail) external {
        emit Said(number);
        require(!fail, "undone");
    }

    function outer(uint256 number) external {
        // Succeeds, but the call around it fails.
        this.say(number, false);
        revert("undone too");
    }

    function logFour() external {
        // Not allowed in a static call, so this event never happens.
        assembly {
            log1(0, 0, 4)
        }
    }

    function run() external {
        emit Said(1);
        try this.say(2, true) {} catch {}
        try this.outer(3) {} catch {}
        (bool ok, ) = address(this).staticcall{gas: 10000}(abi.encodeCall(this.logFour, ()));
        require(!ok);
        this.say(5, false);
    }
}
