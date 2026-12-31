// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import {Till} from "./Till.sol";

/// Sells to anyone and lets a second contract count the money.
contract Shop {
    Till public till;
    uint256 public immutable price;
    uint256[3] public sold;

    constructor(Till till_, uint256 price_) {
        till = till_;
        price = price_;
        sold[0] = 7;
    }

    function run() external returns (uint256) {
        uint256 owed = 0;
        for (uint256 i = 1; i < 3; i++) {
            sold[i] = i * 10;
            owed = owed + sold[i] * price;
        }
        return till.put(owed);
    }
}
