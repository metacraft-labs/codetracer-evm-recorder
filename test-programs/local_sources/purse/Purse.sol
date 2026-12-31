// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Setup {
    uint256 internal unused;
    uint256 internal count;

    function start() external {
        count = 7;
    }
}

contract Purse {
    uint256 internal balance;
    uint256 internal limit;

    constructor(Setup setup) {
        balance = 100;
        (bool ok, ) = address(setup).delegatecall(abi.encodeCall(Setup.start, ()));
        require(ok);
    }

    function spend(uint256 amount) external {
        balance = balance - amount;
        limit = limit + 1;
    }

    function fail() external {
        balance = 5;
        limit = 6;
        revert("undone");
    }
}

contract Shop {
    function run() external {
        Purse purse = new Purse(new Setup());
        try purse.fail() {} catch {}
        purse.spend(30);
        try purse.fail() {} catch {}
        purse.spend(50);
    }
}
