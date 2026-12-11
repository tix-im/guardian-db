# Links as seen from one node: `rttMs`/`jitterMs` are the mean and standard deviation of the round
# trip between two peers, `lossPct` is per direction (with `lossCorrPct` as the probability excess
# of losing the next packet too), `upMbit`/`downMbit` are this node's access rates.
let
  link = {
    jitterMs = 0;
    lossPct = 0;
    lossCorrPct = 0;
  };
in
{
  lan = link // {
    rttMs = 0.5;
    upMbit = 1000;
    downMbit = 1000;
  };
  wan = link // {
    rttMs = 70;
    jitterMs = 3;
    lossPct = 5.0e-2;
    upMbit = 100;
    downMbit = 100;
  };
  intercontinental = link // {
    rttMs = 180;
    jitterMs = 8;
    lossPct = 0.2;
    upMbit = 50;
    downMbit = 50;
  };
  mobile-4g = link // {
    rttMs = 60;
    jitterMs = 12;
    lossPct = 1;
    lossCorrPct = 25;
    upMbit = 10;
    downMbit = 30;
  };
  mobile-poor = link // {
    rttMs = 300;
    jitterMs = 50;
    lossPct = 3;
    lossCorrPct = 30;
    upMbit = 0.5;
    downMbit = 2;
  };
  satellite-geo = link // {
    rttMs = 600;
    jitterMs = 10;
    lossPct = 0.5;
    upMbit = 3;
    downMbit = 25;
  };
  satellite-leo = link // {
    rttMs = 45;
    jitterMs = 10;
    lossPct = 0.5;
    upMbit = 15;
    downMbit = 150;
  };
  asym-dsl = link // {
    rttMs = 25;
    jitterMs = 2;
    lossPct = 5.0e-2;
    upMbit = 1;
    downMbit = 16;
  };
}
